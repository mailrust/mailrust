// SPDX-License-Identifier: AGPL-3.0-only
//! The free mail checks on mailrust.com (`/tools/…`): what SPF, DKIM, DMARC, MX and the
//! blacklists say about any domain a visitor types.
//!
//! The same lookups as the product's Deliverability screen (`health`), but for a stranger's
//! domain and on a public page, so three things are added:
//! - the name is checked letter by letter before it reaches `dig` (a name that starts with
//!   a dash would be read as an option);
//! - a visitor and the whole site have hourly limits, and only a few checks run at once;
//! - an answer is kept for a few minutes, so a reload costs nothing.
//!
//! Everything here waits on the network: call it from a thread for blocking work.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde::Serialize;

use crate::health::{self, Verdict};

/// A domain as typed: an address, a link or a bare name. `None` when it is not a
/// name that DNS could hold.
pub fn clean(raw: &str) -> Option<String> {
    let raw = raw.trim().to_lowercase();
    let raw = raw.trim_start_matches("https://").trim_start_matches("http://");
    let raw = raw.rsplit('@').next().unwrap_or(raw);
    let name = raw.split(['/', '?', '#', ':']).next().unwrap_or("").trim().trim_end_matches('.');
    let name = name.strip_prefix("www.").unwrap_or(name);
    let fits = (3..=253).contains(&name.len())
        && name.contains('.')
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
        // The last part is a zone name, never only digits: an address is not a domain.
        && name.rsplit('.').next().is_some_and(|zone| zone.chars().any(|c| c.is_ascii_lowercase()));
    fits.then(|| name.to_string())
}

/// A DKIM selector as typed: letters, digits, dashes, underscores and dots.
pub fn clean_selector(raw: &str) -> Option<String> {
    let name = raw.trim().to_lowercase();
    let fits = (1..=63).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'));
    fits.then_some(name)
}

/// One mail server of the domain.
#[derive(Debug, Clone, Serialize)]
pub struct Mx {
    pub pref: u32,
    pub host: String,
    pub ips: Vec<String>,
}

/// A DKIM key found under a selector.
#[derive(Debug, Clone, Serialize)]
pub struct Dkim {
    pub selector: String,
    pub record: String,
}

/// One list's answer, with its name for people.
#[derive(Debug, Clone, Serialize)]
pub struct Listed {
    pub name: String,
    pub about: String,
    pub verdict: Verdict,
    pub code: String,
}

/// A sending address and the lists' answers about it.
#[derive(Debug, Clone, Serialize)]
pub struct Address {
    pub ip: String,
    pub ptr: String,
    pub confirmed: bool,
    pub lists: Vec<Listed>,
}

/// One line of the verdict: how bad, which words (`checkup_<code>`), and a value for them.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Finding {
    pub level: &'static str,
    pub code: &'static str,
    pub value: String,
}

/// Everything learned about the domain.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub domain: String,
    pub mx: Vec<Mx>,
    /// Every SPF record: more than one is itself a mistake.
    pub spf: Vec<String>,
    pub spf_lookups: usize,
    pub dmarc: String,
    pub dmarc_tags: Vec<(String, String)>,
    pub dkim: Vec<Dkim>,
    /// The selector the visitor asked about, if any.
    pub selector: String,
    pub mta_sts: bool,
    pub tls_rpt: bool,
    pub bimi: bool,
    /// Blacklists: only when asked for (the deep check).
    pub deep: bool,
    pub addresses: Vec<Address>,
    pub domain_lists: Vec<Listed>,
    pub findings: Vec<Finding>,
    pub counts: (usize, usize, usize),
}

/// The TXT records of a name, long ones glued from their quoted pieces.
fn txt(name: &str) -> Vec<String> {
    health::dig(&["TXT", name])
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().trim_matches('"').replace("\" \"", ""))
        .filter(|line| !line.is_empty())
        .collect()
}

fn spf_of(domain: &str) -> Vec<String> {
    txt(domain).into_iter().filter(|line| line.to_lowercase().starts_with("v=spf1")).collect()
}

/// The terms of an SPF record that cost a DNS lookup, and the names to follow for the
/// count (`include:` and `redirect=`). RFC 7208 allows ten lookups in all.
fn spf_terms(record: &str) -> (usize, Vec<String>) {
    let mut cost = 0;
    let mut follow = Vec::new();
    for term in record.split_whitespace().skip(1) {
        let term = term.trim_start_matches(['+', '-', '~', '?']).to_lowercase();
        if let Some(target) = term.strip_prefix("include:").or_else(|| term.strip_prefix("redirect=")) {
            cost += 1;
            follow.push(target.to_string());
        } else if term == "a" || term == "mx" || term == "ptr" || ["a:", "a/", "mx:", "mx/", "ptr:", "exists:"].iter().any(|at| term.starts_with(at)) {
            cost += 1;
        }
    }
    (cost, follow)
}

/// How many DNS lookups the record costs in all, following its includes. At most
/// twenty records are fetched: past ten the answer is "too many" anyway.
fn spf_lookups(record: &str) -> usize {
    let (mut total, mut queue) = spf_terms(record);
    let mut fetched = 0;
    while let Some(name) = queue.pop() {
        if fetched >= 20 || clean(&name).is_none() {
            break;
        }
        fetched += 1;
        if let Some(next) = spf_of(&name).first() {
            let (cost, follow) = spf_terms(next);
            total += cost;
            queue.extend(follow);
        }
    }
    total
}

/// The tags of a DMARC record, in their order.
fn dmarc_tags(record: &str) -> Vec<(String, String)> {
    record
        .split(';')
        .filter_map(|part| part.split_once('='))
        .map(|(tag, value)| (tag.trim().to_lowercase(), value.trim().to_string()))
        .filter(|(tag, _)| !tag.is_empty())
        .collect()
}

fn mx_of(domain: &str) -> Vec<Mx> {
    let mut mx: Vec<Mx> = health::dig(&["MX", domain])
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (pref, host) = line.trim().split_once(' ')?;
            Some(Mx { pref: pref.parse().ok()?, host: host.trim().trim_end_matches('.').to_lowercase(), ips: Vec::new() })
        })
        .filter(|mx| !mx.host.is_empty())
        .collect();
    mx.sort_by_key(|mx| mx.pref);
    mx.truncate(10);
    let hosts: Vec<String> = mx.iter().map(|one| one.host.clone()).collect();
    let ips: Vec<Vec<String>> = std::thread::scope(|scope| {
        let jobs: Vec<_> = hosts.iter().map(|host| scope.spawn(move || health::addresses_of(host))).collect();
        jobs.into_iter().map(|job| job.join().unwrap_or_default()).collect()
    });
    for (one, found) in mx.iter_mut().zip(ips) {
        one.ips = found;
    }
    mx
}

/// The keys under the visitor's selector, or under the common ones, asked all at once.
fn dkim_of(domain: &str, selector: &str) -> Vec<Dkim> {
    let selectors: Vec<String> = if selector.is_empty() {
        crate::dns::SELECTORS.iter().map(|s| s.to_string()).collect()
    } else {
        vec![selector.to_string()]
    };
    std::thread::scope(|scope| {
        let jobs: Vec<_> = selectors
            .iter()
            .map(|selector| {
                scope.spawn(move || {
                    let record = txt(&format!("{selector}._domainkey.{domain}")).into_iter().find(|line| {
                        let lower = line.to_lowercase().replace(' ', "");
                        lower.contains("p=") && (lower.starts_with("v=dkim1") || lower.contains("k=") || lower.starts_with("p="))
                    });
                    record.map(|record| Dkim { selector: selector.clone(), record })
                })
            })
            .collect();
        jobs.into_iter().filter_map(|job| job.join().ok().flatten()).collect()
    })
}

/// Asks every list at once about one name.
fn ask(lists: &'static [health::List], name: &str) -> Vec<Listed> {
    std::thread::scope(|scope| {
        let jobs: Vec<_> = lists
            .iter()
            .map(|list| scope.spawn(move || {
                let answer = health::dig(&["A", &format!("{name}.{}", health::zone_of(list.zone, ""))]);
                let (verdict, code) = health::read_answer(answer.as_deref());
                Listed { name: list.name.to_string(), about: list.about.to_string(), verdict, code }
            }))
            .collect();
        jobs.into_iter().filter_map(|job| job.join().ok()).collect()
    })
}

/// The blacklists: the addresses of the first two mail servers, and the domain itself.
/// A name without MX is taken for a server itself (`mail.example.com`): its own
/// addresses are asked about.
fn lists_of(domain: &str, mx: &[Mx]) -> (Vec<Address>, Vec<Listed>) {
    let own = if mx.is_empty() { health::addresses_of(domain) } else { Vec::new() };
    let mut ips: Vec<String> = Vec::new();
    for ip in mx.iter().take(2).flat_map(|mx| mx.ips.iter()).chain(own.iter()) {
        if !ips.contains(ip) && !health::is_private(ip) && ips.len() < 4 {
            ips.push(ip.clone());
        }
    }
    std::thread::scope(|scope| {
        let jobs: Vec<_> = ips
            .iter()
            .map(|ip| scope.spawn(move || {
                let ptr = health::dig(&["-x", ip]).unwrap_or_default().lines().next().unwrap_or_default().trim().trim_end_matches('.').to_lowercase();
                let confirmed = !ptr.is_empty() && health::addresses_of(&ptr).contains(ip);
                let lists = health::reversed(ip).map(|name| ask(health::IP_LISTS, &name)).unwrap_or_default();
                Address { ip: ip.clone(), ptr, confirmed, lists }
            }))
            .collect();
        let domain_lists = scope.spawn(|| ask(health::DOMAIN_LISTS, domain));
        let addresses = jobs.into_iter().filter_map(|job| job.join().ok()).collect();
        (addresses, domain_lists.join().unwrap_or_default())
    })
}

/// Every verdict `judge` can give: the site has words for each (`checkup` in the words).
#[cfg(test)]
pub const CODES: [&str; 23] = [
    "mx_missing", "mx_found", "spf_missing", "spf_strict", "spf_soft", "spf_redirect", "spf_open", "spf_lookups", "spf_lookups_ok", "spf_many",
    "dmarc_missing", "dmarc_reject", "dmarc_quarantine", "dmarc_none", "dmarc_pct", "dkim_found", "dkim_unknown", "dkim_missing", "lists_clean", "lists_listed",
    "ptr_missing", "ptr_mismatch", "mta_sts_missing",
];

/// What the records mean, from the worst to the good. Pure: the tests feed it reports.
pub fn judge(report: &Report) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut say = |level: &'static str, code: &'static str, value: String| out.push(Finding { level, code, value });

    if report.mx.is_empty() {
        say("bad", "mx_missing", String::new());
    } else {
        say("ok", "mx_found", report.mx.len().to_string());
    }

    match report.spf.as_slice() {
        [] => say("bad", "spf_missing", String::new()),
        [record] => {
            let lower = record.to_lowercase();
            if lower.contains("-all") {
                say("ok", "spf_strict", String::new());
            } else if lower.contains("~all") {
                say("ok", "spf_soft", String::new());
            } else if lower.contains("redirect=") {
                say("ok", "spf_redirect", String::new());
            } else {
                say("bad", "spf_open", String::new());
            }
            if report.spf_lookups > 10 {
                say("bad", "spf_lookups", report.spf_lookups.to_string());
            } else {
                say("ok", "spf_lookups_ok", report.spf_lookups.to_string());
            }
        }
        _ => say("bad", "spf_many", report.spf.len().to_string()),
    }

    if report.dmarc.is_empty() {
        say("bad", "dmarc_missing", String::new());
    } else {
        let tag = |name: &str| report.dmarc_tags.iter().find(|(tag, _)| tag == name).map(|(_, value)| value.to_lowercase());
        match tag("p").as_deref() {
            Some("reject") => say("ok", "dmarc_reject", String::new()),
            Some("quarantine") => say("ok", "dmarc_quarantine", String::new()),
            _ => say("warn", "dmarc_none", String::new()),
        }
        if let Some(pct) = tag("pct").and_then(|pct| pct.parse::<u32>().ok()).filter(|pct| *pct < 100) {
            say("warn", "dmarc_pct", pct.to_string());
        }
    }

    match (report.dkim.first(), report.selector.is_empty()) {
        (Some(key), _) => say("ok", "dkim_found", key.selector.clone()),
        (None, true) => say("info", "dkim_unknown", String::new()),
        (None, false) => say("bad", "dkim_missing", report.selector.clone()),
    }

    if report.deep {
        let listed: Vec<&Listed> = report.addresses.iter().flat_map(|a| &a.lists).chain(&report.domain_lists).filter(|l| l.verdict == Verdict::Listed).collect();
        if listed.is_empty() {
            say("ok", "lists_clean", String::new());
        } else {
            let names: Vec<&str> = listed.iter().map(|l| l.name.as_str()).collect();
            say("bad", "lists_listed", names.join(", "));
        }
        if report.addresses.iter().any(|a| a.ptr.is_empty()) {
            say("warn", "ptr_missing", String::new());
        } else if report.addresses.iter().any(|a| !a.confirmed) {
            say("warn", "ptr_mismatch", String::new());
        }
    }

    if !report.mta_sts {
        say("info", "mta_sts_missing", String::new());
    }
    out.sort_by_key(|f| match f.level { "bad" => 0, "warn" => 1, "ok" => 2, _ => 3 });
    out
}

/// Checks the domain. `deep` adds the blacklists.
pub fn check(domain: &str, selector: &str, deep: bool) -> Report {
    let domain = domain.to_string();
    let (mx, spf, dmarc, dkim, flags) = std::thread::scope(|scope| {
        let mx = scope.spawn(|| mx_of(&domain));
        let spf = scope.spawn(|| spf_of(&domain));
        let dmarc = scope.spawn(|| txt(&format!("_dmarc.{domain}")).into_iter().find(|line| line.to_lowercase().starts_with("v=dmarc1")).unwrap_or_default());
        let dkim = scope.spawn(|| dkim_of(&domain, selector));
        let flags = scope.spawn(|| {
            let has = |name: String, start: &str| txt(&name).iter().any(|line| line.to_lowercase().replace(' ', "").starts_with(start));
            (has(format!("_mta-sts.{domain}"), "v=stsv1"), has(format!("_smtp._tls.{domain}"), "v=tlsrptv1"), has(format!("default._bimi.{domain}"), "v=bimi1"))
        });
        (mx.join().unwrap_or_default(), spf.join().unwrap_or_default(), dmarc.join().unwrap_or_default(), dkim.join().unwrap_or_default(), flags.join().unwrap_or_default())
    });
    let spf_lookups = spf.first().map(|record| spf_lookups(record)).unwrap_or_default();
    let (addresses, domain_lists) = if deep { lists_of(&domain, &mx) } else { Default::default() };
    let mut report = Report {
        dmarc_tags: dmarc_tags(&dmarc),
        domain,
        mx,
        spf,
        spf_lookups,
        dmarc,
        dkim,
        selector: selector.to_string(),
        mta_sts: flags.0,
        tls_rpt: flags.1,
        bimi: flags.2,
        deep,
        addresses,
        domain_lists,
        ..Default::default()
    };
    report.findings = judge(&report);
    let count = |level: &str| report.findings.iter().filter(|f| f.level == level).count();
    report.counts = (count("ok"), count("warn"), count("bad"));
    report
}

/// Why a check did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// This visitor asked too often this hour.
    Visitor,
    /// The whole site did.
    Site,
}

/// Checks per visitor and for the whole site in an hour. A cached answer is free.
const PER_VISITOR: u32 = 30;
const PER_SITE: u32 = 1500;

static COUNTS: LazyLock<Mutex<(i64, HashMap<String, u32>, u32)>> = LazyLock::new(|| Mutex::new((0, HashMap::new(), 0)));

/// Whether this visitor may run one more check now, counting it.
pub fn allow(visitor: &str) -> Result<(), Refusal> {
    let hour = chrono::Utc::now().timestamp() / 3600;
    let Ok(mut counts) = COUNTS.lock() else { return Err(Refusal::Site) };
    if counts.0 != hour {
        *counts = (hour, HashMap::new(), 0);
    }
    if counts.2 >= PER_SITE {
        return Err(Refusal::Site);
    }
    let mine = counts.1.entry(visitor.to_string()).or_insert(0);
    if *mine >= PER_VISITOR {
        return Err(Refusal::Visitor);
    }
    *mine += 1;
    counts.2 += 1;
    Ok(())
}

/// Answers kept for a few minutes: a reload or a second tool on the same domain is free.
const KEEP: i64 = 300;
type Key = (String, String, bool);
static KEPT: LazyLock<Mutex<HashMap<Key, (i64, Report)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn kept(domain: &str, selector: &str, deep: bool) -> Option<Report> {
    let now = chrono::Utc::now().timestamp();
    let kept = KEPT.lock().ok()?;
    let found = kept.get(&(domain.to_string(), selector.to_string(), deep)).or_else(|| {
        // A deep answer also answers the plain question.
        (!deep).then(|| kept.get(&(domain.to_string(), selector.to_string(), true))).flatten()
    });
    found.filter(|(at, _)| now - at < KEEP).map(|(_, report)| report.clone())
}

pub fn keep(report: &Report) {
    let now = chrono::Utc::now().timestamp();
    if let Ok(mut kept) = KEPT.lock() {
        kept.retain(|_, (at, _)| now - *at < KEEP);
        if kept.len() < 2000 {
            kept.insert((report.domain.clone(), report.selector.clone(), report.deep), (now, report.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_domain_is_taken_from_whatever_was_typed() {
        assert_eq!(clean("Example.COM").as_deref(), Some("example.com"));
        assert_eq!(clean(" https://www.example.com/pricing?x=1 ").as_deref(), Some("example.com"));
        assert_eq!(clean("anna@mail.example.co.uk").as_deref(), Some("mail.example.co.uk"));
        assert_eq!(clean("example.com.").as_deref(), Some("example.com"));
        assert_eq!(clean("xn--80ak6aa92e.com").as_deref(), Some("xn--80ak6aa92e.com"));
    }

    #[test]
    fn what_dig_could_misread_never_reaches_it() {
        for bad in ["-x.example.com", "localhost", "example", "203.0.113.7", "exa mple.com", "ex;ample.com", "a..b.com", "-t", "", "example.com-", "@", "пример.рф"] {
            assert_eq!(clean(bad), None, "{bad}");
        }
        assert_eq!(clean_selector("selector1").as_deref(), Some("selector1"));
        assert_eq!(clean_selector("s1._x"), Some("s1._x".into()));
        for bad in ["-x", ".x", "a b", "a;b", ""] {
            assert_eq!(clean_selector(bad), None, "{bad}");
        }
    }

    #[test]
    fn spf_lookups_are_counted_as_the_standard_does() {
        let (cost, follow) = spf_terms("v=spf1 ip4:203.0.113.0/24 include:_spf.google.com include:spf.protection.outlook.com a mx:mail.example.com ~all");
        assert_eq!((cost, follow), (4, vec!["_spf.google.com".to_string(), "spf.protection.outlook.com".to_string()]));
        assert_eq!(spf_terms("v=spf1 ip4:1.2.3.4 ip6:2001:db8::/32 -all").0, 0);
        assert_eq!(spf_terms("v=spf1 redirect=_spf.example.com").1, vec!["_spf.example.com".to_string()]);
        assert_eq!(spf_terms("v=spf1 +a/24 ?exists:%{i}.example.com ptr -all").0, 3);
    }

    #[test]
    fn dmarc_tags_are_read_in_order() {
        let tags = dmarc_tags("v=DMARC1; p=quarantine; pct=50; rua=mailto:d@example.com;");
        assert_eq!(tags[1], ("p".to_string(), "quarantine".to_string()));
        assert_eq!(tags.len(), 4);
    }

    fn report() -> Report {
        Report {
            domain: "example.com".into(),
            mx: vec![Mx { pref: 10, host: "mx.example.com".into(), ips: vec!["203.0.113.7".into()] }],
            spf: vec!["v=spf1 mx -all".into()],
            spf_lookups: 1,
            dmarc: "v=DMARC1; p=reject".into(),
            dmarc_tags: dmarc_tags("v=DMARC1; p=reject"),
            dkim: vec![Dkim { selector: "google".into(), record: "v=DKIM1; k=rsa; p=MIIB".into() }],
            mta_sts: true,
            ..Default::default()
        }
    }

    #[test]
    fn every_verdict_is_listed_for_the_words() {
        let source = include_str!("checkup.rs");
        for (at, _) in source.match_indices("say(\"") {
            let code = source[at..].split('"').nth(3).unwrap();
            assert!(CODES.contains(&code), "{code} is not in CODES");
        }
    }

    #[test]
    fn a_good_domain_has_only_good_findings() {
        let found = judge(&report());
        assert!(found.iter().all(|f| f.level == "ok"), "{found:?}");
    }

    #[test]
    fn mistakes_come_first_and_are_named() {
        let mut bad = report();
        bad.spf = vec!["v=spf1 +all".into(), "v=spf1 -all".into()];
        bad.dmarc = "v=DMARC1; p=none; pct=20".into();
        bad.dmarc_tags = dmarc_tags(&bad.dmarc);
        bad.dkim.clear();
        bad.selector = "s9".into();
        let codes: Vec<&str> = judge(&bad).iter().map(|f| f.code).collect();
        assert_eq!(codes[..2], ["spf_many", "dkim_missing"]);
        assert!(codes.contains(&"dmarc_none") && codes.contains(&"dmarc_pct"), "{codes:?}");

        let mut empty = Report::default();
        empty.deep = true;
        let codes: Vec<&str> = judge(&empty).iter().map(|f| f.code).collect();
        assert_eq!(codes, ["mx_missing", "spf_missing", "dmarc_missing", "lists_clean", "dkim_unknown", "mta_sts_missing"]);
    }

    #[test]
    fn a_visitor_runs_out_before_the_site_does() {
        let visitor = format!("test-{}", std::process::id());
        for _ in 0..PER_VISITOR {
            assert_eq!(allow(&visitor), Ok(()));
        }
        assert_eq!(allow(&visitor), Err(Refusal::Visitor));
    }
}
