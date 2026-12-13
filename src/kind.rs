// SPDX-License-Identifier: AGPL-3.0-only
//! The kind of an email: from a person, a newsletter or a notification.
//!
//! The inbox is split into three tabs, as in Gmail. But Gmail's emails are
//! sorted by a trained model, while ours are sorted by a rule that can be
//! read and explained: the person must understand why an email lies
//! where it lies, and fix it in one move.
//!
//! - **Newsletter**: it can be unsubscribed from (`List-Unsubscribe`,
//!   `List-Id`), and it is not written by a service mailbox: news, a digest, promotions.
//! - **Notification**: a robot wrote the email about your own affairs: an invoice,
//!   a report, a comment in a task, a bounce, an auto-reply. Such an email
//!   may have an unsubscribe, but the sender gives itself away by its name: `noreply@`,
//!   `billing@`, `notifications@`.
//! - **Primary**: everything else: emails from people.
//!
//! The rule makes mistakes, and that is fine: the person's word wins; see
//! the `sender_kinds` table. Here is only a guess from the email itself.

/// The kind of an email.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    /// From a person: "Primary".
    #[default]
    People,
    /// A newsletter: it can be unsubscribed from.
    News,
    /// A notification: a robot wrote it, there is no unsubscribe.
    Auto,
}

impl Kind {
    #[cfg(test)]
    pub const ALL: [Kind; 3] = [Kind::People, Kind::News, Kind::Auto];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::People => "people",
            Self::News => "news",
            Self::Auto => "auto",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "people" => Some(Self::People),
            "news" => Some(Self::News),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

/// Headers set by issue trackers and monitoring. Their emails
/// sometimes have `List-Unsubscribe` too, but that does not make them a newsletter:
/// they are notifications about one's own affairs.
const TRACKERS: &[&str] = &[
    "x-github-",
    "x-gitlab-",
    "x-jira-",
    "x-sentry-",
    "x-pagerduty-",
    "x-bitbucket-",
    "x-redmine-",
    "x-zabbix",
    "x-cron-env",
    "x-uptimerobot",
];

/// Headers of bulk sending services: the email left not from a mail
/// program but through a service used to send invoices, reports and notifications.
const SENDERS: &[&str] = &[
    "x-ses-",
    "x-sg-",
    "x-mailgun-",
    "x-pm-",
    "x-mandrill-",
    "x-mc-",
    "x-mailjet-",
    "x-sib-",
    "x-campaign",
    "x-rpcampaign",
    "x-csa-complaints",
    "feedback-id",
];

/// Mailbox names that robots write from.
const ROBOTS: &[&str] = &[
    "mailer-daemon",
    "postmaster",
    "notification",
    "notifications",
    "notify",
    "alert",
    "alerts",
    "mailer",
    "bounce",
    "bounces",
    "robot",
    "bot",
    "daemon",
    "cron",
    "root",
    "system",
    "automated",
    "nobody",
    "www-data",
    "apache",
    "nginx",
    "wordpress",
    "receipt",
    "receipts",
    "invoices",
    "statements",
];

/// Service mailboxes that one's own things come from: invoices, orders, access. Without
/// an unsubscribe, a person may sit behind such a mailbox ("accounting"); with
/// an unsubscribe it is surely a machine, and it does not write news.
const DESKS: &[&str] = &[
    "billing",
    "invoice",
    "payment",
    "payments",
    "order",
    "orders",
    "account",
    "accounts",
    "security",
];

/// The kind of an email by its headers.
///
/// `headers` are the headers in order, with folded lines joined;
/// `from` and `reply_to` are addresses already lowercased.
pub fn of_headers(headers: &[(String, String)], from: &str, reply_to: &str) -> Kind {
    let value = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_ascii_lowercase())
    };
    let has = |name: &str| headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name));
    let marked = |prefixes: &[&str]| {
        headers.iter().any(|(n, _)| {
            let n = n.to_ascii_lowercase();
            prefixes.iter().any(|p| n.starts_with(p))
        })
    };

    let local = local_part(from);
    let precedence = value("precedence").unwrap_or_default();

    // Bounces and auto-replies: "the email was not delivered", "I am on vacation".
    if matches!(local.as_str(), "mailer-daemon" | "postmaster")
        || value("auto-submitted").is_some_and(|v| v != "no")
        || precedence == "auto_reply"
        || has("x-autoreply")
        || has("x-autorespond")
        || has("x-failed-recipients")
    {
        return Kind::Auto;
    }

    // Issue trackers and monitoring come before newsletters: they have an unsubscribe,
    // but they are notifications.
    if marked(TRACKERS) {
        return Kind::Auto;
    }

    // It can be unsubscribed from: the email is bulk. What tells a newsletter from a notification
    // is who writes: `news@`, `digest@` or a person's name is
    // reading; `noreply@`, `billing@`, `notifications@` is a message about
    // one's own: an invoice, a report, a comment.
    if value("list-unsubscribe").is_some_and(|v| !v.is_empty()) || has("list-id") {
        return if is_robot(&local) || DESKS.contains(&local.as_str()) { Kind::Auto } else { Kind::News };
    }

    // An email from a site form: a robot sends it, but the reply goes to a person.
    if answers_to_person(from, reply_to) {
        return Kind::People;
    }

    if is_robot(&local)
        || matches!(precedence.as_str(), "bulk" | "list" | "junk")
        || marked(SENDERS)
        || has("x-auto-response-suppress")
    {
        return Kind::Auto;
    }

    Kind::People
}

/// The same, by what is known about the email without the email itself: the addresses and "is there
/// an unsubscribe". For emails whose body is not downloaded yet.
pub fn of_fields(from: &str, reply_to: &str, unsubscribe: bool) -> Kind {
    let local = local_part(from);
    if matches!(local.as_str(), "mailer-daemon" | "postmaster") {
        return Kind::Auto;
    }
    if unsubscribe {
        return if is_robot(&local) || DESKS.contains(&local.as_str()) { Kind::Auto } else { Kind::News };
    }
    if answers_to_person(from, reply_to) {
        return Kind::People;
    }
    if is_robot(&local) { Kind::Auto } else { Kind::People }
}

/// An email from a robot whose reply goes to a person: a request from a site
/// form. Its sender is `wordpress@my-site`, while `Reply-To` holds the address
/// of whoever filled in the form. For the site owner this is a client's email.
///
/// One's own domain in `Reply-To` does not count: that is how a service sends replies to
/// its own support, and that does not make the notification a person's email.
fn answers_to_person(from: &str, reply_to: &str) -> bool {
    let reply_to = reply_to.trim();
    if reply_to.is_empty() || !is_robot(&local_part(from)) {
        return false;
    }
    domain_of(reply_to) != domain_of(from) && !is_robot(&local_part(reply_to))
}

fn is_robot(local: &str) -> bool {
    if ROBOTS.contains(&local) {
        return true;
    }
    // "Do not reply" is written in a dozen ways: noreply, no-reply,
    // no_reply, do-not-reply, donotreply, and with tails like
    // `noreply-billing`.
    let bare: String = local.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    bare.contains("noreply") || bare.contains("donotreply")
}

/// A mailbox name without the tag after the plus: `news+tag@site` → `news`.
fn local_part(address: &str) -> String {
    let local = address.trim().rsplit_once('@').map(|(local, _)| local).unwrap_or(address.trim());
    local.split('+').next().unwrap_or(local).to_ascii_lowercase()
}

fn domain_of(address: &str) -> String {
    address.trim().rsplit_once('@').map(|(_, domain)| domain.to_ascii_lowercase()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(lines: &[(&str, &str)]) -> Vec<(String, String)> {
        lines.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
    }

    #[test]
    fn a_persons_email_stays_in_primary() {
        let h = headers(&[("From", "Olga <olga@partner.test>"), ("Subject", "Invoice")]);
        assert_eq!(of_headers(&h, "olga@partner.test", ""), Kind::People);
        // A person's return address is a person too.
        assert_eq!(of_headers(&h, "olga@partner.test", "olga.v@gmail.com"), Kind::People);
        // Shared company mailboxes are not robots: people sit behind info@ and support@.
        for address in ["info@firm.test", "support@firm.test", "sales@firm.test", "hello@firm.test"] {
            assert_eq!(of_headers(&h, address, ""), Kind::People, "{address}");
        }
    }

    #[test]
    fn what_can_be_unsubscribed_from_is_a_newsletter() {
        let h = headers(&[("List-Unsubscribe", "<mailto:off@news.test>, <https://news.test/off>")]);
        assert_eq!(of_headers(&h, "hello@news.test", ""), Kind::News);
        // A mailing list without an unsubscribe address is one too.
        let h = headers(&[("List-Id", "<dev.lists.project.test>")]);
        assert_eq!(of_headers(&h, "ivan@project.test", ""), Kind::News);
        // An empty header does not count as an unsubscribe.
        let h = headers(&[("List-Unsubscribe", "  ")]);
        assert_eq!(of_headers(&h, "olga@partner.test", ""), Kind::People);
    }

    #[test]
    fn a_service_mailbox_with_an_unsubscribe_is_a_notification_not_a_newsletter() {
        let h = headers(&[("List-Unsubscribe", "<https://cloud.test/off>")]);
        // An invoice, a report, a comment: one can unsubscribe, but it is not reading.
        for address in [
            "noreply@notify.cloud.test",
            "sc-noreply@search.test",
            "no-reply@design.test",
            "notifications@tracker.test",
            "billing@hosting.test",
            "receipts@pay.test",
        ] {
            assert_eq!(of_headers(&h, address, ""), Kind::Auto, "{address}");
        }
        // But news and digests are newsletters, whoever they come from.
        for address in ["digest@media.test", "news@media.test", "hello@startup.test", "ivan@startup.test"] {
            assert_eq!(of_headers(&h, address, ""), Kind::News, "{address}");
        }
        // Without an unsubscribe, a person may sit behind "accounting".
        assert_eq!(of_headers(&headers(&[]), "billing@firm.test", ""), Kind::People);
    }

    #[test]
    fn a_robot_without_an_unsubscribe_is_a_notification() {
        let none = headers(&[]);
        for address in [
            "noreply@hosting.test",
            "no-reply@accounts.test",
            "no_reply@bank.test",
            "do-not-reply@shop.test",
            "noreply-billing@cloud.test",
            "notifications@tracker.test",
            "alerts+prod@monitor.test",
            "root@server.test",
            "wordpress@site.test",
        ] {
            assert_eq!(of_headers(&none, address, ""), Kind::Auto, "{address}");
        }
        // A sending service gives itself away by a header, even when the mailbox is named
        // like a person.
        let h = headers(&[("X-SES-Outgoing", "2026.10.08-54.240.8.1")]);
        assert_eq!(of_headers(&h, "receipts@pay.test", ""), Kind::Auto);
        let h = headers(&[("Precedence", "bulk")]);
        assert_eq!(of_headers(&h, "billing@cloud.test", ""), Kind::Auto);
    }

    #[test]
    fn bounces_and_auto_replies_are_notifications() {
        assert_eq!(of_headers(&headers(&[]), "MAILER-DAEMON@mx.test", ""), Kind::Auto);
        let h = headers(&[("Auto-Submitted", "auto-replied")]);
        assert_eq!(of_headers(&h, "olga@partner.test", ""), Kind::Auto);
        // `Auto-Submitted: no` means exactly the opposite.
        let h = headers(&[("Auto-Submitted", "no")]);
        assert_eq!(of_headers(&h, "olga@partner.test", ""), Kind::People);
    }

    #[test]
    fn a_tracker_with_an_unsubscribe_is_still_a_notification() {
        let h = headers(&[
            ("List-Unsubscribe", "<https://github.test/unsubscribe>"),
            ("List-Id", "acme/mailrust <mailrust.acme.github.test>"),
            ("X-GitHub-Reason", "review_requested"),
        ]);
        assert_eq!(of_headers(&h, "notifications@github.test", ""), Kind::Auto);
    }

    #[test]
    fn a_request_from_a_site_form_is_a_persons_email() {
        let none = headers(&[]);
        // The site's robot, but the reply goes to a client on a foreign domain.
        assert_eq!(of_headers(&none, "wordpress@oilco.test", "alexey@gmail.test"), Kind::People);
        assert_eq!(of_headers(&none, "noreply@oilco.test", "buyer@firm.test"), Kind::People);
        // One's own domain in the return address: the service sends replies to support.
        assert_eq!(of_headers(&none, "noreply@cloud.test", "support@cloud.test"), Kind::Auto);
        // The return address is a robot too.
        assert_eq!(of_headers(&none, "noreply@cloud.test", "no-reply@other.test"), Kind::Auto);
        // But a newsletter with a person's return address stays a newsletter.
        let h = headers(&[("List-Unsubscribe", "<mailto:off@news.test>")]);
        assert_eq!(of_headers(&h, "news@startup.test", "founder@gmail.test"), Kind::News);
    }

    #[test]
    fn without_the_email_itself_the_kind_comes_from_what_there_is() {
        assert_eq!(of_fields("hello@news.test", "", true), Kind::News);
        assert_eq!(of_fields("noreply@cloud.test", "", true), Kind::Auto);
        assert_eq!(of_fields("noreply@cloud.test", "", false), Kind::Auto);
        assert_eq!(of_fields("wordpress@oilco.test", "alexey@gmail.test", false), Kind::People);
        assert_eq!(of_fields("olga@partner.test", "", false), Kind::People);
        assert_eq!(of_fields("postmaster@mx.test", "", true), Kind::Auto);
    }

    #[test]
    fn the_kind_is_read_and_written_as_a_word() {
        for kind in Kind::ALL {
            assert_eq!(Kind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(Kind::parse("spam"), None);
    }
}
