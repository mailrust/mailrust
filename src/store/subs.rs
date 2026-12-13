// SPDX-License-Identifier: AGPL-3.0-only
//! Subscriptions: newsletters grouped by sender.
//!
//! Newsletters pile up unnoticed: you subscribed to one yourself, the rest came
//! after it. Each can be unsubscribed from its own email, but that email
//! has to be found first, and there are dozens. Here they all are in a list (who writes,
//! how much they wrote and when they last did) with one-button unsubscribe.
//!
//! There is no separate subscriptions table: the list is computed from the emails themselves,
//! those carrying `List-Unsubscribe`. Only what the emails lack is stored:
//! whom the person already unsubscribed from and when.

use anyhow::Result;
use rusqlite::params;

use super::Store;

/// A newsletter: the sender and everything known about it from the emails.
#[derive(Debug, Clone)]
pub struct Subscription {
    pub address: String,
    pub name: String,
    /// How many of its emails are in the mail (not counting bin and spam).
    pub letters: i64,
    pub unread: i64,
    pub last_at: i64,
    /// The latest email: we unsubscribe by it: a sender may change
    /// its unsubscribe address from email to email.
    pub message_id: i64,
    /// Its `List-Unsubscribe`.
    pub header: String,
    /// The latest email's file: the other headers are in it.
    pub body_path: Option<String>,
    /// When the person unsubscribed. `None` means they did not.
    pub unsubscribed_at: Option<i64>,
}

impl Store {
    /// The person's newsletters: first those they have not unsubscribed from, and
    /// among them, whoever writes more often.
    pub fn subscriptions(&self, user_id: i64, limit: i64) -> Result<Vec<Subscription>> {
        self.with_conn(|conn| {
            // Next to `max(...)`, plain columns are taken from the row where
            // the maximum is reached: SQLite intends it that way, and
            // the email list relies on the same.
            let mut stmt = conn.prepare(
                "SELECT m.from_addr, m.from_name, m.id, m.list_unsubscribe, m.body_path,
                        max(m.received_at), count(*), sum((m.flags & 1) = 0), u.at
                 FROM messages m
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 JOIN folders f ON f.id = m.folder_id
                 LEFT JOIN unsubscribed u ON u.user_id = ?1 AND u.address = m.from_addr
                 WHERE m.list_unsubscribe IS NOT NULL AND m.from_addr != ''
                   AND coalesce(f.role, '') NOT IN ('sent', 'drafts', 'trash', 'junk')
                 GROUP BY m.from_addr
                 ORDER BY u.at IS NOT NULL, count(*) DESC, max(m.received_at) DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![user_id, limit], |row| {
                Ok(Subscription {
                    address: row.get(0)?,
                    name: row.get(1)?,
                    message_id: row.get(2)?,
                    header: row.get(3)?,
                    body_path: row.get(4)?,
                    last_at: row.get(5)?,
                    letters: row.get(6)?,
                    unread: row.get(7)?,
                    unsubscribed_at: row.get(8)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The latest newsletter email from this sender: the one to
    /// unsubscribe by. `None` means no newsletters from it (or they are someone else's).
    pub fn subscription_letter(&self, user_id: i64, address: &str) -> Result<Option<i64>> {
        self.with_conn(|conn| {
            Ok(rusqlite::OptionalExtension::optional(conn.query_row(
                "SELECT m.id
                 FROM messages m
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 JOIN folders f ON f.id = m.folder_id
                 WHERE m.from_addr = ?2 AND m.list_unsubscribe IS NOT NULL
                   AND coalesce(f.role, '') NOT IN ('sent', 'drafts', 'trash', 'junk')
                 ORDER BY m.received_at DESC
                 LIMIT 1",
                params![user_id, address.trim().to_lowercase()],
                |row| row.get(0),
            ))?)
        })
    }

    /// All newsletter emails from this sender, to remove them at once.
    /// Only those the person may touch, and no more than `limit`.
    pub fn subscription_letters(&self, user_id: i64, address: &str, limit: i64) -> Result<Vec<i64>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id
                 FROM messages m
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 JOIN folders f ON f.id = m.folder_id
                 WHERE m.from_addr = ?2 AND m.list_unsubscribe IS NOT NULL
                   AND coalesce(f.role, '') NOT IN ('sent', 'drafts', 'trash', 'junk')
                 ORDER BY m.received_at DESC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![user_id, address.trim().to_lowercase(), limit], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Remembers that the person unsubscribed from this sender.
    pub fn mark_unsubscribed(&self, user_id: i64, address: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO unsubscribed (user_id, address, at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (user_id, address) DO UPDATE SET at = excluded.at",
                params![user_id, address.trim().to_lowercase(), chrono::Utc::now().timestamp()],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::messages::NewMessage;
    use crate::store::models::{FolderRole, Role, Security};
    use crate::store::users::NewAccount;

    fn folder(store: &Store, account: i64, path: &str, role: FolderRole) -> i64 {
        store.upsert_folder(account, path, path, "/", Some(role), true, Some(1)).unwrap().0
    }

    /// A store with a person, a mailbox and its inbox.
    fn stand() -> (Store, i64, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("test", "long-enough-pass", Role::Admin).unwrap();
        let account = store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: "a".into(),
                    email: "me@site.test".into(),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: "a".into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: "a".into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap();
        let inbox = folder(&store, account, "INBOX", FolderRole::Inbox);
        (store, user, account, inbox)
    }

    fn letter(account: i64, folder: i64, uid: u32, from: &str, name: &str, at: i64, unsubscribe: bool) -> NewMessage {
        NewMessage {
            account_id: account,
            folder_id: folder,
            uid,
            subject: format!("email {uid}"),
            from_addr: from.into(),
            from_name: name.into(),
            received_at: at,
            list_unsubscribe: unsubscribe.then(|| format!("<mailto:off@{}>", from.rsplit('@').next().unwrap())),
            ..NewMessage::default()
        }
    }

    #[test]
    fn newsletters_are_grouped_by_sender() {
        let (store, user, account, inbox) = stand();
        let trash = folder(&store, account, "Trash", FolderRole::Trash);

        // The digest writes three times, the news once, a person without unsubscribe.
        for (uid, at) in [(1, 100), (2, 300), (3, 200)] {
            store.upsert_message(&letter(account, inbox, uid, "digest@media.test", "Digest", at, true)).unwrap();
        }
        store.upsert_message(&letter(account, inbox, 4, "news@shop.test", "Shop", 400, true)).unwrap();
        store.upsert_message(&letter(account, inbox, 5, "olga@partner.test", "Olga", 500, false)).unwrap();
        // An email in the bin is not counted as a newsletter: it was already removed.
        store.upsert_message(&letter(account, trash, 6, "old@gone.test", "Old", 600, true)).unwrap();

        let list = store.subscriptions(user, 50).unwrap();
        let seen: Vec<(&str, i64, i64)> = list.iter().map(|s| (s.address.as_str(), s.letters, s.last_at)).collect();
        // Whoever writes more often is higher; the person and the bin did not get into the list.
        assert_eq!(seen, vec![("digest@media.test", 3, 300), ("news@shop.test", 1, 400)]);
        // We unsubscribe by the latest email, not the first one that comes up.
        let latest = store.subscription_letter(user, "digest@media.test").unwrap().unwrap();
        assert_eq!(list[0].message_id, latest);
        assert_eq!(store.subscription_letters(user, "Digest@Media.test", 50).unwrap().len(), 3);
        assert!(store.subscription_letter(user, "olga@partner.test").unwrap().is_none());

        // Unsubscribed: the newsletter goes down but does not vanish from the list:
        // it shows the request was sent.
        store.mark_unsubscribed(user, "digest@media.test").unwrap();
        let list = store.subscriptions(user, 50).unwrap();
        assert_eq!(list[0].address, "news@shop.test");
        assert!(list[1].unsubscribed_at.is_some() && list[0].unsubscribed_at.is_none());

        // Someone else does not see someone else's newsletters and will not get their emails.
        let stranger = store.create_user("guest", "long-enough-pass", Role::User).unwrap();
        assert!(store.subscriptions(stranger, 50).unwrap().is_empty());
        assert!(store.subscription_letters(stranger, "digest@media.test", 50).unwrap().is_empty());
    }
}
