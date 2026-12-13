// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Deliverability: background work.
//!
//! Three jobs, all about one question: do our emails arrive.
//!
//! - once a day, recheck how the domain looks from outside: records,
//!   the server address's reverse record, blocklists;
//! - wait for the emails sent to oneself as a test and record where
//!   they landed: the inbox or spam;
//! - DMARC reports are parsed as they arrive, together with the rest of the mail (see
//!   `outreach::catch_mail`).

use anyhow::Result;

use crate::health::Health;
use crate::store::Store;

/// How often we recheck a domain ourselves. A domain's records rarely change, but
/// getting onto a blocklist takes hours: a day is the compromise between "finding out
/// in time" and "not pestering other people's name servers over trifles".
const REFRESH: i64 = 24 * 3600;

/// How long we wait for a test email before saying "did not arrive".
/// Mail takes seconds, but greylisting holds the first email from a new
/// address for up to half an hour.
const PROBE_WAIT: i64 = 40 * 60;

/// The Spamhaus key (DQS) is shared by the installation: without it Spamhaus does not answer
/// a public name server.
pub const SPAMHAUS_KEY: &str = "spamhaus_dqs";

/// The domain of an address, in the form DNS is asked about it.
pub fn domain_of(email: &str) -> String {
    email.rsplit_once('@').map(|(_, host)| host.trim().to_lowercase()).unwrap_or_default()
}

/// The domains mailboxes send from, and each one's sending servers. Shared
/// mail services (Gmail, Yandex) do not count: their records and addresses are
/// the service's business, and there is no reason to check them.
pub fn sending_domains(accounts: &[crate::store::users::Account]) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for account in accounts {
        let domain = domain_of(&account.email);
        if domain.is_empty() || crate::logos::is_public_mail(&domain) {
            continue;
        }
        let host = account.smtp_host.trim().to_lowercase();
        match out.iter_mut().find(|(known, _)| *known == domain) {
            Some((_, hosts)) => {
                if !host.is_empty() && !hosts.contains(&host) {
                    hosts.push(host);
                }
            }
            None => out.push((domain, if host.is_empty() { Vec::new() } else { vec![host] })),
        }
    }
    out
}

/// Checks a domain now and remembers the result.
pub async fn check_domain(store: &Store, domain: &str, hosts: Vec<String>) -> Result<Health> {
    let key = store.global_setting(SPAMHAUS_KEY)?.unwrap_or_default();
    let name = domain.to_string();
    // Dozens of `dig` queries with waiting: into a thread for blocking work.
    let health = tokio::task::spawn_blocking(move || crate::health::check(&name, &hosts, &key)).await?;
    store.save_domain_health(domain, &serde_json::to_string(&health)?)?;
    Ok(health)
}

/// What is known about the domain, from memory.
pub fn known(store: &Store, domain: &str) -> Option<Health> {
    let (data, _) = store.domain_health(domain).ok().flatten()?;
    serde_json::from_str(&data).ok()
}

/// The outcome of a background recheck of a domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refreshed {
    pub domain: String,
    /// The domain or its server address got onto a blocklist just now:
    /// the previous check was clean. This must be told at once: emails
    /// get cut from this minute, while the person visits the screen a week later.
    pub newly_listed: bool,
}

/// Rechecks one domain if its check is stale. One per pass:
/// a check is dozens of queries, and the queue of domains must not hold
/// background work for minutes.
pub async fn refresh_stale(store: &Store) -> Result<Option<Refreshed>> {
    let now = chrono::Utc::now().timestamp();
    for (domain, hosts) in sending_domains(&store.all_accounts()?) {
        let fresh = store.domain_health(&domain)?.is_some_and(|(_, at)| now - at < REFRESH);
        if fresh {
            continue;
        }
        let before = known(store, &domain);
        let health = check_domain(store, &domain, hosts).await?;
        return Ok(Some(Refreshed { newly_listed: became_listed(before.as_ref(), &health), domain }));
    }
    Ok(None)
}

/// Whether a domain got onto a blocklist between two checks. The very first
/// check does not count: "just got on" cannot be said about it, and the screen
/// shows its result anyway.
pub fn became_listed(before: Option<&Health>, now: &Health) -> bool {
    before.is_some_and(|before| before.listed() == 0) && now.listed() > 0
}

/// Looks whether test emails arrived and records where they landed.
pub fn settle_probes(store: &Store) -> Result<usize> {
    let now = chrono::Utc::now().timestamp();
    let mut settled = 0usize;

    for probe in store.open_probes(50)? {
        match store.where_landed(probe.to_account, &probe.message_id)? {
            Some((role, spf, dkim, dmarc)) => {
                let verdict = match role.as_str() {
                    "inbox" => "inbox",
                    "junk" => "spam",
                    // A rule or a tab carried the email off to its folder: it
                    // arrived, but not where it is expected.
                    _ => "other",
                };
                store.settle_probe(probe.id, verdict, &spf, &dkim, &dmarc)?;
                settled += 1;
            }
            None if now - probe.sent_at > PROBE_WAIT => {
                store.settle_probe(probe.id, "missing", "", "", "")?;
                settled += 1;
            }
            None => {}
        }
    }

    Ok(settled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::messages::NewMessage;
    use crate::store::models::{FolderRole, Role, Security};
    use crate::store::users::{Account, NewAccount};

    fn mailbox(store: &Store, user: i64, email: &str, host: &str) -> i64 {
        store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: email.into(),
                    email: email.into(),
                    color: "#000000".into(),
                    imap_host: host.into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: email.into(),
                    imap_password: "p".into(),
                    smtp_host: host.into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: email.into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap()
    }

    fn accounts(store: &Store) -> Vec<Account> {
        store.all_accounts().unwrap()
    }

    #[test]
    fn sending_domains_are_collected_without_shared_mail_services() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        mailbox(&store, user, "derek@fornax.test", "mail.fornax.test");
        mailbox(&store, user, "info@fornax.test", "MAIL.fornax.test");
        mailbox(&store, user, "sales@fornax.test", "relay.fornax.test");
        mailbox(&store, user, "me@gmail.com", "smtp.gmail.com");
        mailbox(&store, user, "hello@oilco.test", "mail.oilco.test");

        let mut found = sending_domains(&accounts(&store));
        found.sort();
        assert_eq!(
            found,
            vec![
                ("fornax.test".to_string(), vec!["mail.fornax.test".to_string(), "relay.fornax.test".to_string()]),
                ("oilco.test".to_string(), vec!["mail.oilco.test".to_string()]),
            ]
        );
        assert_eq!(domain_of(" Derek@Fornax.Test "), "fornax.test");
        assert_eq!(domain_of("not an address"), "");
    }

    #[test]
    fn a_delivery_test_records_where_the_email_landed() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let from = mailbox(&store, user, "derek@fornax.test", "mail.fornax.test");
        let to = mailbox(&store, user, "me@seed.test", "mail.seed.test");
        let inbox = store.upsert_folder(to, "INBOX", "INBOX", "/", Some(FolderRole::Inbox), true, Some(1)).unwrap().0;
        let junk = store.upsert_folder(to, "Spam", "Spam", "/", Some(FolderRole::Junk), true, Some(1)).unwrap().0;
        let sent = store.upsert_folder(from, "Sent", "Sent", "/", Some(FolderRole::Sent), true, Some(1)).unwrap().0;

        let landed = |account: i64, folder: i64, uid: u32, id: &str, dkim: &str| {
            store
                .upsert_message(&NewMessage {
                    account_id: account,
                    folder_id: folder,
                    uid,
                    message_id: Some(id.into()),
                    subject: "Delivery test".into(),
                    received_at: 100,
                    spf_result: Some("pass".into()),
                    dkim_result: Some(dkim.into()),
                    dmarc_result: Some("pass".into()),
                    ..NewMessage::default()
                })
                .unwrap()
        };

        let good = store.start_probe(user, from, to, "good@fornax.test").unwrap();
        let spam = store.start_probe(user, from, to, "spam@fornax.test").unwrap();
        let slow = store.start_probe(user, from, to, "slow@fornax.test").unwrap();
        let lost = store.start_probe(user, from, to, "lost@fornax.test").unwrap();
        store
            .with_conn(|conn| Ok(conn.execute("UPDATE delivery_probes SET sent_at = sent_at - 3600 WHERE id = ?1", [lost])?))
            .unwrap();

        landed(to, inbox, 1, "good@fornax.test", "pass");
        landed(to, junk, 1, "spam@fornax.test", "fail");
        // One's own copy in Sent does not count as "arrived".
        landed(from, sent, 1, "slow@fornax.test", "pass");

        assert_eq!(settle_probes(&store).unwrap(), 3);
        let state = |id: i64| {
            let probe = store.probes_of(user, 10).unwrap().into_iter().find(|p| p.id == id).unwrap();
            (probe.verdict, probe.dkim)
        };
        assert_eq!(state(good), ("inbox".into(), "pass".into()));
        assert_eq!(state(spam), ("spam".into(), "fail".into()));
        // The email is still on its way: wait; not arrived in time: "did not arrive".
        assert_eq!(state(slow), (String::new(), String::new()));
        assert_eq!(state(lost), ("missing".into(), String::new()));
        // A second pass does not touch what is decided.
        assert_eq!(settle_probes(&store).unwrap(), 0);
        assert_eq!(store.probes_of(user, 10).unwrap()[0].from_email, "derek@fornax.test");
    }

    #[test]
    fn dmarc_reports_add_up_by_domain_and_are_not_doubled() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let other = store.create_user("other", "long-enough-pass", Role::User).unwrap();
        let account = mailbox(&store, user, "dmarc@fornax.test", "mail.fornax.test");

        let row = |ip: &str, count: i64, dkim: &str, spf: &str, disposition: &str| crate::dmarc::Row {
            source_ip: ip.into(),
            count,
            disposition: disposition.into(),
            dkim: dkim.into(),
            spf: spf.into(),
            header_from: "fornax.test".into(),
        };
        let report = crate::dmarc::Report {
            org: "google.com".into(),
            report_id: "r1".into(),
            domain: "fornax.test".into(),
            begin: 1_000,
            end: 2_000,
            rows: vec![
                row("203.0.113.7", 40, "pass", "pass", "none"),
                // The signature did not match, but the server is ours: the email passed.
                row("203.0.113.7", 2, "fail", "pass", "none"),
                row("198.51.100.9", 5, "fail", "fail", "quarantine"),
                row("198.51.100.20", 1, "fail", "fail", "reject"),
            ],
        };
        assert_eq!(store.add_dmarc_rows(account, &report).unwrap(), 4);
        // The same report a second time: nothing new.
        assert_eq!(store.add_dmarc_rows(account, &report).unwrap(), 0);
        let mut yahoo = report.clone();
        yahoo.org = "Yahoo".into();
        yahoo.report_id = "y1".into();
        yahoo.rows.truncate(1);
        store.add_dmarc_rows(account, &yahoo).unwrap();

        let summary = store.dmarc_summary(user, "FORNAX.test", 0).unwrap();
        assert_eq!((summary.total, summary.passed, summary.last_at), (88, 82, Some(2_000)));
        assert_eq!(
            summary.failing,
            vec![("198.51.100.9".to_string(), 5, "quarantine".to_string()), ("198.51.100.20".to_string(), 1, "reject".to_string())]
        );
        assert_eq!(summary.orgs, vec![("google.com".to_string(), 48), ("Yahoo".to_string(), 40)]);

        // Older than the period does not count; reports are not visible to someone else.
        assert_eq!(store.dmarc_summary(user, "fornax.test", 5_000).unwrap(), Default::default());
        assert_eq!(store.dmarc_summary(other, "fornax.test", 0).unwrap().total, 0);
    }

    #[test]
    fn a_blocklisting_is_reported_when_the_domain_just_got_on() {
        use crate::health::{Address, Listing, Verdict};
        let with = |verdict: Verdict| Health {
            addresses: vec![Address {
                ip: "192.88.99.7".into(),
                lists: vec![Listing { zone: "bl.spamcop.net".into(), verdict, code: String::new() }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (clean, listed, unknown) = (with(Verdict::Clean), with(Verdict::Listed), with(Verdict::Unknown));
        assert!(became_listed(Some(&clean), &listed));
        // Already listed: no second alarm; the first check neither.
        assert!(!became_listed(Some(&listed), &listed));
        assert!(!became_listed(None, &listed));
        // "No answer" is not "listed".
        assert!(!became_listed(Some(&clean), &unknown));
        assert!(!became_listed(Some(&clean), &clean));
    }

    #[test]
    fn domain_health_is_remembered_and_read() {
        let store = Store::open_in_memory().unwrap();
        assert!(known(&store, "fornax.test").is_none());
        let health = Health { domain: "fornax.test".into(), spf: "v=spf1 -all".into(), ..Default::default() };
        store.save_domain_health("Fornax.Test", &serde_json::to_string(&health).unwrap()).unwrap();
        assert_eq!(known(&store, "fornax.test").unwrap().spf, "v=spf1 -all");
        // A repeated write replaces the earlier one.
        store.save_domain_health("fornax.test", "{\"domain\":\"fornax.test\",\"checked_at\":5,\"mx\":[],\"spf\":\"\",\"dkim\":\"\",\"dmarc\":\"\",\"mta_sts\":false,\"tls_rpt\":false,\"bimi\":false,\"addresses\":[],\"lists\":[]}").unwrap();
        assert_eq!(known(&store, "fornax.test").unwrap().spf, "");
        // The installation's shared setting is stored apart from people's settings.
        assert_eq!(store.global_setting(SPAMHAUS_KEY).unwrap(), None);
        store.set_global_setting(SPAMHAUS_KEY, Some("abc")).unwrap();
        assert_eq!(store.global_setting(SPAMHAUS_KEY).unwrap().as_deref(), Some("abc"));
        store.set_global_setting(SPAMHAUS_KEY, None).unwrap();
        assert_eq!(store.global_setting(SPAMHAUS_KEY).unwrap(), None);
    }
}
