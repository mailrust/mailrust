// SPDX-License-Identifier: AGPL-3.0-only
//! The email header analyzer on mailrust.com (`/tools/email-header-analyzer`): a visitor
//! pastes the headers of one email and reads what they say: who sent it, which servers
//! it passed and how long each one held it, and what SPF, DKIM and DMARC decided.
//!
//! Pure text work: nothing is looked up and nothing is kept. The headers live in memory
//! for the one request; they are never written to disk or to the log.

use chrono::{DateTime, FixedOffset};
use serde::Serialize;

use crate::checkup::Finding;

/// The most text read: real headers are a few kilobytes, a long chain twenty.
pub const MAX_LEN: usize = 64 * 1024;

/// One server the email passed, oldest first.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Hop {
    pub n: usize,
    pub from: String,
    pub by: String,
    pub with: String,
    pub ip: String,
    /// When the server took it, as written.
    pub at: String,
    /// Seconds since the hop before, when both times are readable.
    pub delay: Option<i64>,
    /// The same, for people: "4 s", "12 min".
    pub delay_text: String,
}

/// One authentication result: spf, dkim, dmarc, arc.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Auth {
    pub method: String,
    pub result: String,
    /// The domain or address the result is about, when given.
    pub about: String,
}

/// Everything read from the headers.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Analysis {
    /// The headers people look for first: From, To, Subject, Date and the rest, in that order.
    pub summary: Vec<(String, String)>,
    pub hops: Vec<Hop>,
    pub total_text: String,
    pub auth: Vec<Auth>,
    /// The DKIM signatures: signing domain and selector.
    pub signatures: Vec<(String, String)>,
    pub findings: Vec<Finding>,
    pub counts: (usize, usize, usize),
    /// How many header fields were read.
    pub fields: usize,
}

/// Every verdict `analyze` can give: the site has words for each (`headers` in the words).
#[cfg(test)]
pub const CODES: [&str; 17] = [
    "empty", "spf_pass", "spf_fail", "spf_none", "dkim_pass", "dkim_fail", "dkim_none", "dmarc_pass", "dmarc_fail", "dmarc_none",
    "no_results", "reply_to", "dkim_unaligned", "slow_hop", "delivered", "spam_flag", "hops",
];

/// The header fields: names in lower case, values unfolded, in their order.
fn fields(raw: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let text = raw.replace("\r\n", "\n");
    for line in text.trim_start_matches(['\n', ' ', '\t']).lines() {
        if line.trim().is_empty() {
            // The body starts after the first empty line.
            if !out.is_empty() {
                break;
            }
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if let Some(last) = out.last_mut() {
                last.1.push(' ');
                last.1.push_str(line.trim());
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            if !name.is_empty() && !name.contains(' ') && name.len() <= 80 {
                out.push((name.to_lowercase(), value.trim().to_string()));
            }
        }
    }
    out
}

/// A date as mail writes it: "Mon, 14 Dec 2026 10:02:03 +0000 (UTC)".
fn date(text: &str) -> Option<DateTime<FixedOffset>> {
    let mut text = text.trim().to_string();
    while let (Some(open), Some(close)) = (text.find('('), text.rfind(')')) {
        if close < open {
            break;
        }
        text.replace_range(open..=close, "");
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    DateTime::parse_from_rfc2822(&text).ok()
}

/// The word after `key` in a Received line ("from", "by", "with").
fn word_after(text: &str, key: &str) -> String {
    let lower = text.to_lowercase();
    let needle = format!("{key} ");
    let at = if lower.starts_with(&needle) { Some(0) } else { lower.find(&format!(" {needle}")).map(|at| at + 1) };
    at.map(|at| text[at + needle.len()..].split_whitespace().next().unwrap_or_default().trim_matches([';', '(', ')']).to_string()).unwrap_or_default()
}

/// The first address in square brackets, or after "from …(… x.x.x.x)".
fn ip_in(text: &str) -> String {
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let tail = &rest[open + 1..];
        let Some(close) = tail.find(']') else { break };
        let inside = tail[..close].trim_start_matches("IPv6:").trim_start_matches("ipv6:");
        if inside.parse::<std::net::IpAddr>().is_ok() {
            return inside.to_string();
        }
        rest = &tail[close..];
    }
    String::new()
}

/// One Received field.
fn hop(value: &str) -> Hop {
    let (route, at) = value.rsplit_once(';').unwrap_or((value, ""));
    let from_part = route.to_lowercase().find(" by ").map(|end| &route[..end]).unwrap_or(route);
    Hop { from: word_after(route, "from"), by: word_after(route, "by"), with: word_after(route, "with"), ip: ip_in(from_part), at: at.trim().to_string(), ..Default::default() }
}

/// "4 s", "12 min", "3 h 5 min".
pub fn duration(seconds: i64) -> String {
    let s = seconds.max(0);
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s / 60),
        _ => {
            let m = (s % 3600) / 60;
            if m == 0 { format!("{} h", s / 3600) } else { format!("{} h {m} min", s / 3600) }
        }
    }
}

/// The address part of "Name <a@b>", lower case.
fn address(value: &str) -> String {
    let inner = value.rsplit_once('<').and_then(|(_, rest)| rest.split_once('>')).map(|(a, _)| a).unwrap_or(value);
    inner.trim().trim_matches(['"', '\'']).to_lowercase()
}

fn domain_of(addr: &str) -> String {
    addr.rsplit_once('@').map(|(_, d)| d.trim().trim_end_matches('>').to_string()).unwrap_or_default()
}

/// Whether one domain is the other or under it: relaxed alignment, close enough here.
fn aligned(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}")))
}

/// The results in an Authentication-Results field: "spf=pass smtp.mailfrom=…".
fn results(value: &str) -> Vec<Auth> {
    let mut out: Vec<Auth> = Vec::new();
    for part in value.split(';').skip(1) {
        let mut words = part.split_whitespace();
        let Some((method, result)) = words.next().and_then(|w| w.split_once('=')) else { continue };
        let method = method.trim().to_lowercase();
        if !matches!(method.as_str(), "spf" | "dkim" | "dmarc" | "arc") {
            continue;
        }
        let about = words
            .filter_map(|w| w.split_once('='))
            .find(|(k, _)| matches!(k.to_lowercase().as_str(), "smtp.mailfrom" | "header.d" | "header.i" | "header.from" | "smtp.helo"))
            .map(|(_, v)| v.trim_matches([';', '"', ')', '(']).to_string())
            .unwrap_or_default();
        out.push(Auth { method, result: result.trim().trim_matches(['(', ')', ';']).to_lowercase(), about });
    }
    out
}

/// The tags of a DKIM-Signature: d= and s=.
fn signature(value: &str) -> Option<(String, String)> {
    let tag = |name: &str| value.split(';').filter_map(|p| p.split_once('=')).find(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_lowercase());
    Some((tag("d")?, tag("s").unwrap_or_default()))
}

/// Reads pasted headers. Pure: nothing is looked up.
pub fn analyze(raw: &str) -> Analysis {
    let raw: String = raw.chars().take(MAX_LEN).collect();
    let all = fields(&raw);
    let get = |name: &str| all.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()).unwrap_or_default();
    let mut a = Analysis { fields: all.len(), ..Default::default() };
    let mut out = Vec::new();
    let mut say = |level: &'static str, code: &'static str, value: String| out.push(Finding { level, code, value });

    for name in ["from", "to", "subject", "date", "reply-to", "return-path", "message-id"] {
        let value = get(name);
        if !value.is_empty() {
            a.summary.push((name.to_string(), value.chars().take(300).collect()));
        }
    }

    // Received fields are added on top: the oldest is the last one.
    let mut hops: Vec<Hop> = all.iter().filter(|(n, _)| n == "received").map(|(_, v)| hop(v)).collect();
    hops.reverse();
    hops.truncate(60);
    let times: Vec<Option<DateTime<FixedOffset>>> = hops.iter().map(|h| date(&h.at)).collect();
    for i in 0..hops.len() {
        hops[i].n = i + 1;
        if i > 0 {
            if let (Some(before), Some(now)) = (times[i - 1], times[i]) {
                let seconds = (now - before).num_seconds();
                hops[i].delay = Some(seconds.max(0));
                hops[i].delay_text = duration(seconds);
            }
        }
    }
    let known: Vec<DateTime<FixedOffset>> = times.iter().flatten().copied().collect();
    let sent = date(&get("date"));
    let first = sent.or(known.first().copied());
    if let (Some(first), Some(last)) = (first, known.last()) {
        a.total_text = duration((*last - first).num_seconds());
    }

    // The receiving side's verdict: the topmost Authentication-Results is the closest to the inbox.
    if let Some((_, value)) = all.iter().find(|(n, _)| n == "authentication-results") {
        a.auth = results(value);
    }
    if !a.auth.iter().any(|x| x.method == "spf") {
        let spf = get("received-spf");
        if let Some(word) = spf.split_whitespace().next() {
            a.auth.push(Auth { method: "spf".into(), result: word.to_lowercase(), about: String::new() });
        }
    }
    a.signatures = all.iter().filter(|(n, _)| n == "dkim-signature").filter_map(|(_, v)| signature(v)).collect();

    if all.is_empty() || (a.summary.is_empty() && hops.is_empty()) {
        say("bad", "empty", String::new());
        a.findings = out;
        a.counts = (0, 0, 1);
        return a;
    }

    let from_domain = domain_of(&address(&get("from")));
    if a.auth.is_empty() {
        say("info", "no_results", String::new());
    }
    for method in ["spf", "dkim", "dmarc"] {
        let Some(found) = a.auth.iter().find(|x| x.method == method) else { continue };
        // A pass names what passed; anything else also says how it failed.
        let value = match (found.result.as_str(), found.about.is_empty()) {
            (_, true) => found.result.clone(),
            ("pass", false) => found.about.trim_start_matches('@').to_string(),
            (_, false) => format!("{} ({})", found.result, found.about),
        };
        let (level, code) = match (method, found.result.as_str()) {
            ("spf", "pass") => ("ok", "spf_pass"),
            ("spf", "none" | "neutral") => ("warn", "spf_none"),
            ("spf", _) => ("bad", "spf_fail"),
            ("dkim", "pass") => ("ok", "dkim_pass"),
            ("dkim", "none") => ("warn", "dkim_none"),
            ("dkim", _) => ("bad", "dkim_fail"),
            ("dmarc", "pass") => ("ok", "dmarc_pass"),
            ("dmarc", "none") => ("warn", "dmarc_none"),
            (_, _) => ("bad", "dmarc_fail"),
        };
        say(level, code, value);
    }

    let reply = domain_of(&address(&get("reply-to")));
    if !reply.is_empty() && !from_domain.is_empty() && !aligned(&reply, &from_domain) {
        say("warn", "reply_to", reply);
    }
    if !from_domain.is_empty() && !a.signatures.is_empty() && !a.signatures.iter().any(|(d, _)| aligned(d, &from_domain)) {
        say("warn", "dkim_unaligned", a.signatures[0].0.clone());
    }
    if get("x-spam-flag").trim().eq_ignore_ascii_case("yes") || get("x-spam-status").to_lowercase().starts_with("yes") {
        say("bad", "spam_flag", String::new());
    }
    if let Some(slow) = hops.iter().filter(|h| h.delay.unwrap_or(0) >= 300).max_by_key(|h| h.delay) {
        say("warn", "slow_hop", format!("{} at hop {}", slow.delay_text, slow.n));
    }
    if !a.total_text.is_empty() {
        say("ok", "delivered", a.total_text.clone());
    }
    say("info", "hops", hops.len().to_string());

    out.sort_by_key(|f| match f.level { "bad" => 0, "warn" => 1, "ok" => 2, _ => 3 });
    let count = |level: &str| out.iter().filter(|f| f.level == level).count();
    a.counts = (count("ok"), count("warn"), count("bad"));
    a.findings = out;
    a.hops = hops;
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "Delivered-To: anna@example.org\r
Received: by 2002:a05:6a10:1::1 with SMTP id x1csp1;\r
        Mon, 14 Dec 2026 10:02:09 -0800 (PST)\r
Received: from mail.shop.example (mail.shop.example. [203.0.113.7])\r
        by mx.google.com with ESMTPS id y2si3\r
        for <anna@example.org>; Mon, 14 Dec 2026 10:02:05 -0800 (PST)\r
Received: from app.internal (unknown [10.0.0.5])\r
        by mail.shop.example (Postfix) with ESMTP id ABC;\r
        Mon, 14 Dec 2026 17:55:00 +0000 (UTC)\r
Authentication-Results: mx.google.com;\r
       dkim=pass header.i=@shop.example header.s=s1;\r
       spf=softfail (google.com: domain of transitioning bounce@shop.example) smtp.mailfrom=bounce@shop.example;\r
       dmarc=pass (p=REJECT) header.from=shop.example\r
DKIM-Signature: v=1; a=rsa-sha256; d=shop.example; s=s1; h=from:to; b=abc\r
From: Shop <news@shop.example>\r
Reply-To: help@other.example\r
To: anna@example.org\r
Subject: Your order\r
Date: Mon, 14 Dec 2026 17:54:58 +0000\r
\r
Body text: Received: from nowhere\r
";

    #[test]
    fn the_chain_is_read_oldest_first_with_its_delays() {
        let a = analyze(SAMPLE);
        assert_eq!(a.hops.len(), 3);
        assert_eq!(a.hops[0].by, "mail.shop.example");
        assert_eq!(a.hops[0].ip, "10.0.0.5");
        assert_eq!(a.hops[1].from, "mail.shop.example");
        assert_eq!(a.hops[1].ip, "203.0.113.7");
        assert_eq!(a.hops[1].delay, Some(425));
        assert_eq!(a.hops[1].delay_text, "7 min");
        assert_eq!(a.hops[2].delay, Some(4));
        assert_eq!(a.total_text, "7 min");
        assert_eq!(a.summary[0], ("from".to_string(), "Shop <news@shop.example>".to_string()));
    }

    #[test]
    fn results_and_warnings_are_named() {
        let a = analyze(SAMPLE);
        let codes: Vec<&str> = a.findings.iter().map(|f| f.code).collect();
        assert_eq!(&codes[..1], ["spf_fail"]);
        assert!(codes.contains(&"dkim_pass") && codes.contains(&"dmarc_pass"), "{codes:?}");
        assert!(codes.contains(&"reply_to") && codes.contains(&"slow_hop") && codes.contains(&"delivered"), "{codes:?}");
        assert!(!codes.contains(&"dkim_unaligned"), "{codes:?}");
        assert_eq!(a.signatures, vec![("shop.example".to_string(), "s1".to_string())]);
        assert_eq!(a.auth[1], Auth { method: "spf".into(), result: "softfail".into(), about: "bounce@shop.example".into() });
    }

    #[test]
    fn text_that_is_not_headers_says_so() {
        for junk in ["", "hello there", "\n\n\n", "just: one"] {
            let a = analyze(junk);
            assert_eq!(a.findings[0].code, "empty", "{junk:?}");
        }
    }

    #[test]
    fn durations_read_like_people_say_them() {
        assert_eq!(duration(4), "4 s");
        assert_eq!(duration(125), "2 min");
        assert_eq!(duration(3 * 3600 + 300), "3 h 5 min");
        assert_eq!(duration(-5), "0 s");
    }

    #[test]
    fn every_verdict_is_listed_for_the_words() {
        let source = include_str!("headers.rs");
        for (at, _) in source.match_indices("\"ok\", \"").chain(source.match_indices("\"bad\", \"")).chain(source.match_indices("\"warn\", \"")).chain(source.match_indices("\"info\", \"")) {
            let code = source[at..].split('"').nth(3).unwrap();
            assert!(CODES.contains(&code), "{code} is not in CODES");
        }
    }
}
