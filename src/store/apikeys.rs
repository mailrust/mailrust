// SPDX-License-Identifier: AGPL-3.0-only
//! Site keys: a site sends emails and passes subscribers with them.
//!
//! A site has no need to know the person's password, and must not: the password opens all
//! the mail, while the site needs one thing: to send "your order is received". A key gives
//! exactly that, from one named mailbox and no more than the named number of emails
//! a day. The key itself is shown once and not stored: the database holds its
//! fingerprint, and a leaked database does not let anyone write in someone else's name.

use anyhow::Result;
use rusqlite::{OptionalExtension, named_params, params};
use sha2::{Digest, Sha256};

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// How many emails a day a key allows if the person did not name another number.
pub const DAILY_LIMIT: i64 = 1000;

/// The beginning of every key: the key is recognised by it in logs and in leak
/// searches.
pub const PREFIX: &str = "mr_";

/// A site key as it is seen on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiKey {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    /// The first characters of the key, to recognise it in the list.
    pub prefix: String,
    pub account_id: i64,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    /// How many emails were sent with the key today.
    pub used_today: i64,
    pub daily_limit: i64,
    /// Whether the key may pass recipients into campaigns and change their fate.
    pub leads: bool,
}

/// An email sent by a site with a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiSend {
    pub id: i64,
    pub key_id: i64,
    pub user_id: i64,
    pub account_id: i64,
    pub to_addr: String,
    pub subject: String,
    pub message_id: String,
    pub queued_at: i64,
    pub sent_at: Option<i64>,
    pub failed: Option<String>,
    pub bounce: String,
}

/// The key columns. The "today" count is computed on the fly: yesterday's count in
/// the database is already zero, even though nobody reset it.
const KEY: &str = "id, user_id, name, prefix, account_id, created_at, last_used_at,
    CASE WHEN used_day = :day THEN used_count ELSE 0 END, daily_limit, leads";

fn row_to_key(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKey> {
    Ok(ApiKey {
        id: row.get(0)?,
        user_id: row.get(1)?,
        name: row.get(2)?,
        prefix: row.get(3)?,
        account_id: row.get(4)?,
        created_at: row.get(5)?,
        last_used_at: row.get(6)?,
        used_today: row.get(7)?,
        daily_limit: row.get(8)?,
        leads: row.get::<_, i64>(9)? != 0,
    })
}

const SEND: &str = "id, key_id, user_id, account_id, to_addr, subject, message_id, queued_at, sent_at, failed, bounce";

fn row_to_send(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiSend> {
    Ok(ApiSend {
        id: row.get(0)?,
        key_id: row.get(1)?,
        user_id: row.get(2)?,
        account_id: row.get(3)?,
        to_addr: row.get(4)?,
        subject: row.get(5)?,
        message_id: row.get(6)?,
        queued_at: row.get(7)?,
        sent_at: row.get(8)?,
        failed: row.get(9)?,
        bounce: row.get(10)?,
    })
}

/// The key's fingerprint: what lies in the database instead of it.
pub fn digest(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

impl Store {
    /// Creates a key. Returns its id and the key itself, the only time:
    /// there is nowhere else to learn it again.
    pub fn create_api_key(&self, user_id: i64, name: &str, account_id: i64, daily_limit: i64) -> Result<(i64, String)> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_key_name"));
        let secret = format!("{PREFIX}{}", super::outreach::new_token()?);
        let prefix: String = secret.chars().take(PREFIX.len() + 6).collect();
        let limit = if daily_limit > 0 { daily_limit.min(100_000) } else { DAILY_LIMIT };
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO api_keys (user_id, name, prefix, digest, account_id, created_at, daily_limit)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![user_id, name, prefix, digest(&secret), account_id, now(), limit],
            )?;
            Ok((conn.last_insert_rowid(), secret))
        })
    }

    /// A person's keys, newest first.
    pub fn api_keys_of(&self, user_id: i64) -> Result<Vec<ApiKey>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {KEY} FROM api_keys WHERE user_id = :user ORDER BY created_at DESC, id DESC"))?;
            let rows = stmt.query_map(named_params! { ":user": user_id, ":day": today() }, row_to_key)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Gives the key the right to campaign recipients, or takes it away.
    pub fn set_api_key_leads(&self, user_id: i64, id: i64, leads: bool) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.execute("UPDATE api_keys SET leads = ?1 WHERE id = ?2 AND user_id = ?3", params![leads as i64, id, user_id])? > 0))
    }

    /// Revokes a key: from this second nothing leaves with it.
    pub fn drop_api_key(&self, user_id: i64, id: i64) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM api_keys WHERE id = ?1 AND user_id = ?2", params![id, user_id])? > 0))
    }

    /// Whose key this is. Looked up by fingerprint: the key itself is not in the database.
    pub fn api_key_by_secret(&self, secret: &str) -> Result<Option<ApiKey>> {
        if !secret.starts_with(PREFIX) {
            return Ok(None);
        }
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {KEY} FROM api_keys WHERE digest = :digest"),
                    named_params! { ":digest": digest(secret), ":day": today() },
                    row_to_key,
                )
                .optional()?)
        })
    }

    /// Counts emails against the key. `false` means the daily limit does not allow it:
    /// then nothing is counted.
    pub fn count_api_send(&self, key_id: i64, letters: i64) -> Result<bool> {
        let day = today();
        self.with_conn(|conn| {
            let taken = conn.execute(
                "UPDATE api_keys
                 SET used_count = CASE WHEN used_day = ?2 THEN used_count ELSE 0 END + ?3, used_day = ?2, last_used_at = ?4
                 WHERE id = ?1 AND CASE WHEN used_day = ?2 THEN used_count ELSE 0 END + ?3 <= daily_limit",
                params![key_id, day, letters, now()],
            )?;
            Ok(taken > 0)
        })
    }

    /// The key was asked for something other than sending: we note that it is alive.
    pub fn touch_api_key(&self, key_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE api_keys SET last_used_at = ?2 WHERE id = ?1", params![key_id, now()])?;
            Ok(())
        })
    }

    /// Records a site email together with its place in the send queue.
    pub fn record_api_send(&self, key: &ApiKey, to: &str, subject: &str, message_id: &str, outbox_id: i64) -> Result<i64> {
        let subject: String = subject.chars().take(300).collect();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO api_sends (key_id, user_id, account_id, to_addr, subject, message_id, outbox_id, queued_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![key.id, key.user_id, key.account_id, to.trim().to_lowercase(), subject, message_id, outbox_id, now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// The send queue reports how it ended: the email has gone. Returns
    /// the email record: the webhook will be told about it.
    pub fn api_sent(&self, outbox_id: i64) -> Result<Option<ApiSend>> {
        self.with_conn(|conn| {
            let send = conn
                .query_row(
                    &format!("SELECT {SEND} FROM api_sends WHERE outbox_id = ?1 ORDER BY id DESC LIMIT 1"),
                    params![outbox_id],
                    row_to_send,
                )
                .optional()?;
            conn.execute(
                "UPDATE api_sends SET sent_at = ?2, failed = NULL, outbox_id = NULL WHERE outbox_id = ?1",
                params![outbox_id, now()],
            )?;
            Ok(send)
        })
    }

    /// …or it has not gone, for good. Returns the email record: it shows
    /// whom it was for.
    pub fn api_failed(&self, outbox_id: i64, error: &str) -> Result<Option<ApiSend>> {
        let error: String = error.chars().take(300).collect();
        self.with_conn(|conn| {
            let send = conn
                .query_row(
                    &format!("SELECT {SEND} FROM api_sends WHERE outbox_id = ?1 ORDER BY id DESC LIMIT 1"),
                    params![outbox_id],
                    row_to_send,
                )
                .optional()?;
            conn.execute("UPDATE api_sends SET failed = ?2, outbox_id = NULL WHERE outbox_id = ?1", params![outbox_id, error])?;
            Ok(send)
        })
    }

    /// A site email by the email id, for a bounce.
    pub fn api_send_by_message(&self, message_id: &str) -> Result<Option<ApiSend>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {SEND} FROM api_sends WHERE message_id = ?1 ORDER BY id DESC LIMIT 1"),
                    params![message_id],
                    row_to_send,
                )
                .optional()?)
        })
    }

    /// The last site email to this address from this mailbox, when the bounce
    /// did not name the email id.
    pub fn last_api_send_to(&self, account_id: i64, address: &str, since: i64) -> Result<Option<ApiSend>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {SEND} FROM api_sends
                         WHERE to_addr = ?2 AND account_id = ?1 AND queued_at >= ?3 AND sent_at IS NOT NULL
                         ORDER BY id DESC LIMIT 1"
                    ),
                    params![account_id, address.trim(), since],
                    row_to_send,
                )
                .optional()?)
        })
    }

    /// A site email bounced. `false` means the bounce for it is already recorded.
    pub fn api_send_bounced(&self, id: i64, fate: &str) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE api_sends SET bounced_at = ?2, bounce = ?3 WHERE id = ?1 AND bounced_at IS NULL",
                params![id, now(), fate],
            )? > 0)
        })
    }

    /// Removes site emails older than the given minute from the log. A bounce
    /// for such an email will not come any more, while it takes up space.
    pub fn forget_old_api_sends(&self, before: i64) -> Result<usize> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM api_sends WHERE queued_at < ?1", params![before])?))
    }

    /// A person's latest site emails, for the screen.
    pub fn api_sends_of(&self, user_id: i64, limit: i64) -> Result<Vec<ApiSend>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {SEND} FROM api_sends WHERE user_id = ?1 ORDER BY queued_at DESC, id DESC LIMIT ?2"))?;
            let rows = stmt.query_map(params![user_id, limit], row_to_send)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::{Role, Security};
    use crate::store::users::NewAccount;

    /// A person and their mailbox: the key sends from a real mailbox.
    fn stand() -> (Store, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let account = store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: "Fornax".into(),
                    email: "shop@fornax.test".into(),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: "shop@fornax.test".into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: "shop@fornax.test".into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap();
        (store, user, account)
    }

    #[test]
    fn a_key_is_shown_once_and_found_by_fingerprint() {
        let (store, user, account) = stand();
        let (id, secret) = store.create_api_key(user, " fornax site ", account, 0).unwrap();
        assert!(secret.starts_with("mr_") && secret.len() == 35, "{secret}");

        let listed = store.api_keys_of(user).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].id, listed[0].name.as_str(), listed[0].account_id, listed[0].daily_limit), (id, "fornax site", account, DAILY_LIMIT));
        assert_eq!(listed[0].prefix, secret[..9]);
        // The key itself is not in the database: neither whole nor as a piece longer than the beginning.
        let dump: String = store
            .with_conn(|conn| Ok(conn.query_row("SELECT prefix || '|' || digest || '|' || name FROM api_keys", [], |row| row.get(0))?))
            .unwrap();
        assert!(!dump.contains(&secret) && !dump.contains(&secret[12..]), "{dump}");

        assert_eq!(store.api_key_by_secret(&secret).unwrap().map(|key| key.id), Some(id));
        assert_eq!(store.api_key_by_secret(&format!(" {secret}\n")).unwrap().map(|key| key.id), None, "the key is compared as sent");
        assert!(store.api_key_by_secret("mr_00000000000000000000000000000000").unwrap().is_none());
        assert!(store.api_key_by_secret("").unwrap().is_none());
        assert!(store.create_api_key(user, "  ", account, 0).is_err());

        // Someone else's key cannot be revoked; one's own is revoked at once.
        let other = store.create_user("other", "long-enough-pass", Role::User).unwrap();
        assert!(!store.drop_api_key(other, id).unwrap());
        assert!(store.api_keys_of(other).unwrap().is_empty());
        assert!(store.drop_api_key(user, id).unwrap());
        assert!(store.api_key_by_secret(&secret).unwrap().is_none());
    }

    #[test]
    fn a_keys_daily_limit_is_counted_by_emails() {
        let (store, user, account) = stand();
        let (id, secret) = store.create_api_key(user, "Site", account, 3).unwrap();
        assert!(store.count_api_send(id, 2).unwrap());
        // Two emails have already gone: two more do not fit, and nothing is counted.
        assert!(!store.count_api_send(id, 2).unwrap());
        assert!(store.count_api_send(id, 1).unwrap());
        assert!(!store.count_api_send(id, 1).unwrap());
        let key = store.api_key_by_secret(&secret).unwrap().unwrap();
        assert_eq!((key.used_today, key.last_used_at.is_some()), (3, true));

        // A new day: the count starts from zero.
        store.with_conn(|conn| Ok(conn.execute("UPDATE api_keys SET used_day = '2020-01-01'", [])?)).unwrap();
        assert_eq!(store.api_key_by_secret(&secret).unwrap().unwrap().used_today, 0);
        assert!(store.count_api_send(id, 3).unwrap());
    }

    #[test]
    fn emails_not_written_by_a_person_are_not_visible_in_the_outbox() {
        let (store, user, account) = stand();
        let put = |subject: &str, kind: &str| {
            let id = store
                .enqueue_mail(&crate::store::outbox::NewQueued {
                    user_id: user,
                    account_id: account,
                    subject: subject.into(),
                    recipients: vec!["olga@partner.test".into()],
                    raw: b"raw".to_vec(),
                    message_id: format!("{kind}-1@fornax.test"),
                    send_at: 0,
                })
                .unwrap();
            if !kind.is_empty() {
                store.set_mail_kind(id, kind).unwrap();
            }
            id
        };
        let own = put("My own email", "");
        let site = put("Order received", "api");
        let service = put("Confirm your subscription", "service");
        let campaign = put("Campaign email", "campaign");

        // "Outbox" holds one's own and the campaign; the site email and the confirmation are not there.
        let mut shown: Vec<i64> = store.list_outbox(user).unwrap().iter().map(|mail| mail.id).collect();
        shown.sort();
        assert_eq!(shown, vec![own, campaign]);
        assert_eq!(store.count_outbox(user).unwrap(), 2);
        assert_eq!(store.list_queue(user).unwrap().len(), 4);

        // They cannot be cancelled or hurried by hand…
        assert!(store.cancel_mail(user, site).unwrap().is_none());
        assert!(store.cancel_mail(user, service).unwrap().is_none());
        assert_eq!(store.list_queue(user).unwrap().len(), 4);
        // …but the send queue takes them like all the rest.
        assert_eq!(store.take_due_mail(10).unwrap().len(), 4);
    }

    #[test]
    fn a_site_email_remembers_its_fate() {
        let (store, user, account) = stand();
        let (_, secret) = store.create_api_key(user, "Site", account, 0).unwrap();
        let key = store.api_key_by_secret(&secret).unwrap().unwrap();

        let first = store.record_api_send(&key, "Olga@Partner.test", "Order received", "a1@fornax.test", 11).unwrap();
        store.record_api_send(&key, "ivan@site.test", "Order received", "a2@fornax.test", 12).unwrap();
        store.api_sent(11).unwrap();
        assert_eq!(store.api_failed(12, "550 5.1.1 User unknown").unwrap().map(|send| send.to_addr), Some("ivan@site.test".to_string()));
        assert!(store.api_failed(12, "retry").unwrap().is_none(), "the link to the queue is removed: there is nobody to write to a second time");

        let journal = store.api_sends_of(user, 10).unwrap();
        assert_eq!(journal.len(), 2);
        let by = |to: &str| journal.iter().find(|send| send.to_addr == to).cloned().unwrap();
        assert!(by("olga@partner.test").sent_at.is_some() && by("olga@partner.test").failed.is_none());
        assert_eq!(by("ivan@site.test").failed.as_deref(), Some("550 5.1.1 User unknown"));

        // A bounce finds the email by id or by address; a second time is not an event.
        assert_eq!(store.api_send_by_message("a1@fornax.test").unwrap().map(|send| send.id), Some(first));
        assert_eq!(store.last_api_send_to(account, "OLGA@partner.test", 0).unwrap().map(|send| send.id), Some(first));
        assert!(store.last_api_send_to(account, "ivan@site.test", 0).unwrap().is_none(), "an email that never left could not bounce");
        assert!(store.api_send_bounced(first, "hard").unwrap());
        assert!(!store.api_send_bounced(first, "hard").unwrap());

        // The key was revoked: the emails stayed emails.
        store.drop_api_key(user, key.id).unwrap();
        assert_eq!(store.api_sends_of(user, 10).unwrap().len(), 2);

        // The log is not eternal: old entries are removed, fresh ones stay.
        assert_eq!(store.forget_old_api_sends(now() - 3600).unwrap(), 0);
        assert_eq!(store.api_sends_of(user, 10).unwrap().len(), 2);
        assert_eq!(store.forget_old_api_sends(now() + 3600).unwrap(), 2);
        assert!(store.api_sends_of(user, 10).unwrap().is_empty());
    }
}
