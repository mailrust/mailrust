// SPDX-License-Identifier: AGPL-3.0-only
//! Deliverability: what mail services see when they look at our domain and
//! at our server's address.
//!
//! An email that "left" is not yet an email that arrived. Between them
//! stand other people's checks: is the email signed, is this server allowed
//! to write on behalf of the domain, is its address listed among
//! spammers. Each of them is visible from outside: we can check it ourselves
//! before the first recipient finds the email in spam.
//!
//! Here is everything that can be learned without other people's keys and dashboards: domain records,
//! the server address's reverse record, blacklists. We use the system `dig`,
//! like `dns.rs`: it waits on the network, so it must be called from a thread for
//! blocking work.

use std::process::Command;

use serde::{Deserialize, Serialize};

/// What a list answered about an address or domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Clean,
    Listed,
    /// The list did not answer or refused to answer our name server.
    /// Not knowing is not "clean": that is how we show it.
    Unknown,
}

/// A blacklist: where to ask and where to go if you ended up on it.
pub struct List {
    pub zone: &'static str,
    pub name: &'static str,
    pub about: &'static str,
}

/// Server address lists: the ones mail services look at.
pub const IP_LISTS: &[List] = &[
    List { zone: "zen.spamhaus.org", name: "Spamhaus ZEN", about: "https://check.spamhaus.org/" },
    List { zone: "bl.spamcop.net", name: "SpamCop", about: "https://www.spamcop.net/bl.shtml" },
    List { zone: "b.barracudacentral.org", name: "Barracuda", about: "https://www.barracudacentral.org/lookups" },
    List { zone: "psbl.surriel.com", name: "PSBL", about: "https://psbl.org/" },
    List { zone: "bl.mailspike.net", name: "Mailspike", about: "https://mailspike.io/ip_verify" },
    List { zone: "dnsbl-1.uceprotect.net", name: "UCEPROTECT 1", about: "https://www.uceprotect.net/en/rblcheck.php" },
    List { zone: "dnsbl.dronebl.org", name: "DroneBL", about: "https://dronebl.org/lookup" },
    List { zone: "bl.blocklist.de", name: "blocklist.de", about: "https://www.blocklist.de/en/search.html" },
    List { zone: "truncate.gbudb.net", name: "GBUdb", about: "http://www.gbudb.com/truncate/" },
    List { zone: "db.wpbl.info", name: "WPBL", about: "http://www.wpbl.info/" },
];

/// Domain lists: links and the sender address in the email itself are judged by them.
pub const DOMAIN_LISTS: &[List] = &[
    List { zone: "dbl.spamhaus.org", name: "Spamhaus DBL", about: "https://check.spamhaus.org/" },
    List { zone: "multi.surbl.org", name: "SURBL", about: "https://surbl.org/surbl-analysis" },
    List { zone: "multi.uribl.com", name: "URIBL", about: "https://admin.uribl.com/" },
];

/// One list's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub zone: String,
    pub verdict: Verdict,
    /// The answer code: it shows what the listing was for (`127.0.0.4`) or why
    /// the list would not answer (`127.255.255.254`).
    pub code: String,
}

/// The sending server's address and what is known about it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    pub ip: String,
    /// The reverse record: the name the address calls itself.
    pub ptr: String,
    /// The name from the reverse record leads back to this address. Without this,
    /// big services do not accept emails at all.
    pub confirmed: bool,
    pub lists: Vec<Listing>,
}

/// Everything we managed to learn about the domain.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub domain: String,
    pub checked_at: i64,
    pub mx: Vec<String>,
    pub spf: String,
    pub dkim: String,
    pub dmarc: String,
    pub mta_sts: bool,
    pub tls_rpt: bool,
    pub bimi: bool,
    pub addresses: Vec<Address>,
    pub lists: Vec<Listing>,
}

/// How strict the SPF record is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spf {
    Missing,
    /// `-all`: a foreign server cannot write on behalf of the domain.
    Strict,
    /// `~all`: it can, but the email gets marked. Acceptable.
    Soft,
    /// `?all` and `+all`: the record exists but forbids nothing: no protection at all.
    Open,
}

/// The DMARC policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dmarc {
    Missing,
    /// `p=none`: "do nothing". The record exists, the protection does not.
    Watch,
    Quarantine,
    Reject,
}

impl Health {
    pub fn spf_kind(&self) -> Spf {
        let record = self.spf.to_lowercase();
        if record.is_empty() {
            Spf::Missing
        } else if record.contains("-all") {
            Spf::Strict
        } else if record.contains("~all") {
            Spf::Soft
        } else {
            Spf::Open
        }
    }

    pub fn dmarc_kind(&self) -> Dmarc {
        let record = self.dmarc.to_lowercase().replace(' ', "");
        if record.is_empty() {
            Dmarc::Missing
        } else if record.contains("p=reject") {
            Dmarc::Reject
        } else if record.contains("p=quarantine") {
            Dmarc::Quarantine
        } else {
            Dmarc::Watch
        }
    }

    /// Where the domain asks for DMARC reports to be sent, if it asks.
    pub fn dmarc_reports_to(&self) -> Option<String> {
        self.dmarc
            .split(';')
            .map(str::trim)
            .find_map(|part| part.strip_prefix("rua=").or_else(|| part.strip_prefix("RUA=")))
            .map(|list| list.replace("mailto:", "").trim().to_string())
            .filter(|list| !list.is_empty())
    }

    /// In how many lists the domain and its addresses are listed.
    pub fn listed(&self) -> usize {
        self.addresses
            .iter()
            .flat_map(|address| &address.lists)
            .chain(&self.lists)
            .filter(|listing| listing.verdict == Verdict::Listed)
            .count()
    }

    /// What the domain lacks for its emails to arrive, from the main things to
    /// the secondary. Word keys: `delivery_gap_<…>`.
    pub fn gaps(&self) -> Vec<&'static str> {
        let mut gaps = Vec::new();
        if self.listed() > 0 {
            gaps.push("listed");
        }
        if self.mx.is_empty() {
            gaps.push("mx");
        }
        match self.spf_kind() {
            Spf::Missing => gaps.push("spf"),
            Spf::Open => gaps.push("spf_open"),
            _ => {}
        }
        if self.dkim.is_empty() {
            gaps.push("dkim");
        }
        match self.dmarc_kind() {
            Dmarc::Missing => gaps.push("dmarc"),
            Dmarc::Watch => gaps.push("dmarc_none"),
            _ => {}
        }
        if self.addresses.iter().any(|address| address.ptr.is_empty()) {
            gaps.push("ptr");
        } else if self.addresses.iter().any(|address| !address.confirmed) {
            gaps.push("ptr_mismatch");
        }
        gaps
    }
}

pub(crate) fn dig(args: &[&str]) -> Option<String> {
    let out = Command::new("dig").args(["+short", "+time=2", "+tries=1"]).args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // A `dig` failure prints a line with two semicolons: that is not
    // "no records" but "no answer".
    if !out.status.success() || text.contains(";;") {
        return None;
    }
    Some(text)
}

/// The address reversed: that is how blacklists are asked about it:
/// `203.0.113.7` → `7.113.0.203`. For IPv6, one hex
/// digit at a time, also from the end.
pub fn reversed(ip: &str) -> Option<String> {
    match ip.trim().parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            Some(format!("{d}.{c}.{b}.{a}"))
        }
        std::net::IpAddr::V6(v6) => Some(
            v6.octets()
                .iter()
                .rev()
                .flat_map(|byte| [byte & 0x0f, byte >> 4])
                .map(|nibble| format!("{nibble:x}"))
                .collect::<Vec<_>>()
                .join("."),
        ),
    }
}

/// Reads a blacklist's answer.
///
/// A list answers with an address from 127.0.0.0/8: none means clean; one means
/// listed. But some addresses of this block mean "ask differently":
/// Spamhaus answers shared name servers that way (and a hoster's is shared),
/// URIBL and SURBL answer so to those who ask too much. Taking such an answer
/// for "listed" would scare the person with trouble that does not exist.
pub fn read_answer(answer: Option<&str>) -> (Verdict, String) {
    let Some(answer) = answer else {
        return (Verdict::Unknown, String::new());
    };
    let codes: Vec<&str> = answer.lines().map(str::trim).filter(|line| line.starts_with("127.")).collect();
    let Some(first) = codes.first() else {
        return (Verdict::Clean, String::new());
    };
    let refused = codes.iter().any(|code| code.starts_with("127.255.255.") || *code == "127.0.0.1");
    if refused {
        (Verdict::Unknown, first.to_string())
    } else {
        (Verdict::Listed, first.to_string())
    }
}

/// The list's zone, with the Spamhaus key if there is one.
///
/// Spamhaus does not answer shared name servers; to those who got a
/// free key from it, it answers on its own zone with the key in the name.
pub(crate) fn zone_of(zone: &str, spamhaus_key: &str) -> String {
    let key = spamhaus_key.trim();
    match zone {
        "zen.spamhaus.org" if !key.is_empty() => format!("{key}.zen.dq.spamhaus.net"),
        "dbl.spamhaus.org" if !key.is_empty() => format!("{key}.dbl.dq.spamhaus.net"),
        other => other.to_string(),
    }
}

fn ask_lists(lists: &[List], name: &str, spamhaus_key: &str) -> Vec<Listing> {
    lists
        .iter()
        .map(|list| {
            let answer = dig(&["A", &format!("{name}.{}", zone_of(list.zone, spamhaus_key))]);
            let (verdict, code) = read_answer(answer.as_deref());
            Listing { zone: list.zone.to_string(), verdict, code }
        })
        .collect()
}

/// The addresses the sending server writes to the world from: the addresses of its name.
pub(crate) fn addresses_of(host: &str) -> Vec<String> {
    let host = host.trim().trim_end_matches('.');
    if host.parse::<std::net::IpAddr>().is_ok() {
        return vec![host.to_string()];
    }
    let mut out = Vec::new();
    for kind in ["A", "AAAA"] {
        for line in dig(&[kind, host]).unwrap_or_default().lines() {
            let line = line.trim();
            if line.parse::<std::net::IpAddr>().is_ok() && !out.contains(&line.to_string()) {
                out.push(line.to_string());
            }
        }
    }
    out
}

/// Whether this is one of the addresses not visible outside. Asking blacklists
/// about such an address is pointless: it does not exist in the world.
pub(crate) fn is_private(ip: &str) -> bool {
    ip.parse::<std::net::IpAddr>().map(|ip| !crate::outbound::is_public(ip)).unwrap_or(true)
}

fn txt(name: &str, start: &str) -> String {
    dig(&["TXT", name])
        .unwrap_or_default()
        .lines()
        // A long record comes in quoted pieces: we glue them.
        .map(|line| line.replace("\" \"", "").trim_matches('"').to_string())
        .find(|line| line.to_lowercase().starts_with(start))
        .unwrap_or_default()
}

/// Checks the whole domain. `hosts` are the sending servers of mailboxes on this
/// domain; `spamhaus_key` is the Spamhaus key if one is set up.
///
/// Goes to the network with dozens of requests and waits: call it from a thread for
/// blocking work.
pub fn check(domain: &str, hosts: &[String], spamhaus_key: &str) -> Health {
    let domain = domain.trim().trim_end_matches('.').to_lowercase();
    let records = crate::dns::check_now(&domain);

    let mut health = Health {
        domain: domain.clone(),
        checked_at: chrono::Utc::now().timestamp(),
        mx: records.mx.clone(),
        spf: records.spf.clone().unwrap_or_default(),
        dkim: records.dkim_selector.clone().unwrap_or_default(),
        dmarc: records.dmarc.clone().unwrap_or_default(),
        mta_sts: !txt(&format!("_mta-sts.{domain}"), "v=stsv1").is_empty(),
        tls_rpt: !txt(&format!("_smtp._tls.{domain}"), "v=tlsrptv1").is_empty(),
        bimi: !txt(&format!("default._bimi.{domain}"), "v=bimi1").is_empty(),
        ..Default::default()
    };

    // The sending server is sometimes named by an internal address: the client stands on the same
    // machine as the mail and goes to it via `127.0.0.1`. Outward, such a
    // machine writes from its external address, the same one the domain
    // receives mail on. That is the one we check.
    let visible = hosts.iter().flat_map(|host| addresses_of(host)).any(|ip| !is_private(&ip));
    let mail_hosts: Vec<String> = if visible {
        Vec::new()
    } else {
        records
            .mx
            .iter()
            .filter_map(|line| line.split_whitespace().last())
            .map(|host| host.trim_end_matches('.').to_lowercase())
            .filter(|host| !host.is_empty())
            .take(MX_FALLBACK)
            .collect()
    };

    let mut seen: Vec<String> = Vec::new();
    for host in hosts.iter().chain(&mail_hosts) {
        for ip in addresses_of(host) {
            if seen.contains(&ip) || is_private(&ip) {
                continue;
            }
            seen.push(ip.clone());

            let ptr = dig(&["-x", &ip])
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .trim_end_matches('.')
                .to_lowercase();
            let confirmed = !ptr.is_empty() && addresses_of(&ptr).contains(&ip);
            let lists = reversed(&ip).map(|name| ask_lists(IP_LISTS, &name, spamhaus_key)).unwrap_or_default();
            health.addresses.push(Address { ip, ptr, confirmed, lists });
        }
    }

    health.lists = ask_lists(DOMAIN_LISTS, &domain, spamhaus_key);
    health
}

/// How many of the domain's mail servers we look at when the sending server
/// is not visible from outside.
const MX_FALLBACK: usize = 2;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_is_reversed_for_the_list_query() {
        assert_eq!(reversed("203.0.113.7").as_deref(), Some("7.113.0.203"));
        assert_eq!(reversed(" 93.184.216.34 ").as_deref(), Some("34.216.184.93"));
        assert_eq!(
            reversed("2001:db8::1").as_deref(),
            Some("1.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.8.b.d.0.1.0.0.2")
        );
        assert_eq!(reversed("mail.fornax.test"), None);
    }

    #[test]
    fn a_list_answer_is_read_without_false_alarm() {
        // No record: clean.
        assert_eq!(read_answer(Some("")), (Verdict::Clean, String::new()));
        // Listed: with the code saying why.
        assert_eq!(read_answer(Some("127.0.0.4\n127.0.0.2")), (Verdict::Listed, "127.0.0.4".into()));
        // The list refused to answer a shared name server: that is not "listed".
        assert_eq!(read_answer(Some("127.255.255.254")), (Verdict::Unknown, "127.255.255.254".into()));
        assert_eq!(read_answer(Some("127.0.0.1")), (Verdict::Unknown, "127.0.0.1".into()));
        // The list did not answer at all.
        assert_eq!(read_answer(None), (Verdict::Unknown, String::new()));
        // Something foreign in the answer is not a list code.
        assert_eq!(read_answer(Some("mail.example.com.")), (Verdict::Clean, String::new()));
    }

    #[test]
    fn the_spamhaus_key_changes_only_its_zones() {
        assert_eq!(zone_of("zen.spamhaus.org", ""), "zen.spamhaus.org");
        assert_eq!(zone_of("zen.spamhaus.org", " abc123 "), "abc123.zen.dq.spamhaus.net");
        assert_eq!(zone_of("dbl.spamhaus.org", "abc123"), "abc123.dbl.dq.spamhaus.net");
        assert_eq!(zone_of("bl.spamcop.net", "abc123"), "bl.spamcop.net");
    }

    fn sample() -> Health {
        Health {
            domain: "fornax.test".into(),
            mx: vec!["10 mail.fornax.test.".into()],
            spf: "v=spf1 mx -all".into(),
            dkim: "default".into(),
            dmarc: "v=DMARC1; p=quarantine; rua=mailto:dmarc@fornax.test".into(),
            addresses: vec![Address {
                ip: "203.0.113.7".into(),
                ptr: "mail.fornax.test".into(),
                confirmed: true,
                lists: vec![Listing { zone: "bl.spamcop.net".into(), verdict: Verdict::Clean, code: String::new() }],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_configured_domain_has_no_gaps() {
        let health = sample();
        assert_eq!((health.spf_kind(), health.dmarc_kind()), (Spf::Strict, Dmarc::Quarantine));
        assert_eq!(health.dmarc_reports_to().as_deref(), Some("dmarc@fornax.test"));
        assert!(health.gaps().is_empty(), "{:?}", health.gaps());
    }

    #[test]
    fn gaps_are_named_from_the_main_to_the_secondary() {
        let mut health = sample();
        health.spf = "v=spf1 +all".into();
        health.dkim.clear();
        health.dmarc = "v=DMARC1; p=none".into();
        health.addresses[0].confirmed = false;
        health.addresses[0].lists[0] = Listing { zone: "bl.spamcop.net".into(), verdict: Verdict::Listed, code: "127.0.0.2".into() };
        assert_eq!(health.gaps(), vec!["listed", "spf_open", "dkim", "dmarc_none", "ptr_mismatch"]);
        assert_eq!(health.listed(), 1);
        assert_eq!(health.dmarc_reports_to(), None);

        // "Could not find out" is not "listed".
        health.addresses[0].lists[0].verdict = Verdict::Unknown;
        assert_eq!(health.listed(), 0);

        let empty = Health::default();
        assert_eq!(empty.gaps(), vec!["mx", "spf", "dkim", "dmarc"]);
    }

    #[test]
    fn domain_health_survives_a_trip_to_the_database() {
        let health = sample();
        let stored = serde_json::to_string(&health).unwrap();
        assert_eq!(serde_json::from_str::<Health>(&stored).unwrap(), health);
    }
}
