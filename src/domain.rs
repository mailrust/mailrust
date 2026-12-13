// SPDX-License-Identifier: AGPL-3.0-only
//! Domain names: which "owner" a name belongs to.
//!
//! `mail.notion.so`, `e.stripe.com` and `stripe.com` are one and the same
//! sender. This matters in two places: when checking an email's signature against
//! the sender's address and when fetching a site's icon.

/// Two-part zones where sites register at the third level:
/// `bbc.co.uk` is the owner, not a subdomain of `co.uk`.
///
/// There is no full list of zones here and none is needed: a mistake in a rare zone only means
/// that two different sites count as one owner where that is
/// decoration (an icon) or a hint (the "verified" mark), not a lock.
const DOUBLE_ZONES: [&str; 44] = [
    "co.uk", "org.uk", "ac.uk", "gov.uk", "me.uk", "ltd.uk",
    "com.au", "net.au", "org.au", "co.nz", "org.nz",
    "co.jp", "ne.jp", "or.jp", "co.kr", "co.in", "co.il", "co.za", "co.id", "co.th",
    "com.br", "com.mx", "com.ar", "com.co", "com.tr", "com.cn", "com.hk", "com.sg",
    "com.tw", "com.my", "com.ph", "com.vn", "com.pl", "com.ua", "co.ua", "in.ua",
    "kiev.ua", "com.ru", "org.ru", "net.ru", "msk.ru", "spb.ru", "com.kz", "com.by",
];

/// The owner name: the last two levels, three in a two-part zone.
pub fn base(domain: &str) -> String {
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = domain.split('.').collect();

    let keep = if labels.len() >= 3
        && DOUBLE_ZONES.contains(&labels[labels.len() - 2..].join(".").as_str())
    {
        3
    } else {
        2
    };

    labels[labels.len().saturating_sub(keep)..].join(".")
}

/// Whether two names have the same owner.
pub fn same_owner(a: &str, b: &str) -> bool {
    let (a, b) = (base(a), base(b));
    !a.is_empty() && a.contains('.') && a == b
}

/// The domain from an address string: `"Name" <a@mail.example.com>` → `mail.example.com`.
pub fn of_address(value: &str) -> Option<String> {
    let after = &value[value.rfind('@')? + 1..];
    let domain: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    let domain = domain.trim_matches('.').to_ascii_lowercase();
    (domain.contains('.')).then_some(domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_is_found_under_subdomains() {
        assert_eq!(base("mail.notion.so"), "notion.so");
        assert_eq!(base("e.stripe.com"), "stripe.com");
        assert_eq!(base("stripe.com"), "stripe.com");
        assert_eq!(base("News.BBC.co.uk."), "bbc.co.uk");
        assert_eq!(base("shop.example.com.ua"), "example.com.ua");
        assert_eq!(base("localhost"), "localhost");
    }

    #[test]
    fn a_foreign_name_with_a_similar_tail_is_not_the_owner() {
        assert!(same_owner("mail.paypal.com", "paypal.com"));
        assert!(!same_owner("paypal.com.evil.test", "paypal.com"));
        assert!(!same_owner("paypa1.com", "paypal.com"));
        assert!(!same_owner("localhost", "localhost"));
    }

    #[test]
    fn domain_is_taken_from_the_sender_string() {
        assert_eq!(of_address("\"Stripe\" <receipts@stripe.com>").as_deref(), Some("stripe.com"));
        assert_eq!(of_address("a@Mail.Example.COM").as_deref(), Some("mail.example.com"));
        assert_eq!(of_address("no address"), None);
        assert_eq!(of_address("a@localhost"), None);
    }
}
