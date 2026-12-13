// SPDX-License-Identifier: AGPL-3.0-only
//! Reactions to emails: an icon instead of a reply.
//!
//! A reaction travels by mail as an email (see `mailview::reaction_of`). Here is
//! what has been processed from such emails: which icon stands under which email
//! and from whom. The reaction email itself leaves the lists: it
//! said all it could, and as a "👍" line in the inbox it would only get in the way.

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;

use super::Store;

/// How many days a reaction waits for the email it was put on.
const WAIT_DAYS: i64 = 30;

/// An icon under an email: how many times it was put and by whom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reaction {
    pub emoji: String,
    pub count: i64,
    /// Who put it: names separated by commas, for the tooltip.
    pub who: String,
    /// The person themselves is among those who put it.
    pub mine: bool,
}

/// Finds the emails the mailbox's not yet placed reactions were put on,
/// and puts the icons in place.
///
/// A reaction may arrive before the email it answers: that one lies
/// in Sent, and folders sync one after another. So we try
/// every time a new email appears in the mailbox, not once at
/// the moment the reaction arrives.
pub(crate) fn adopt(conn: &Connection, account_id: i64) -> Result<usize> {
    // We wait for the email a month, from the day the reaction appeared here, not from
    // the date it carries: a migrated archive is older than any term,
    // and its emails arrive in random order. A reaction whose email has not
    // arrived in a month is for an email we do not and will not have; going through
    // such ones on every new email forever makes no sense.
    let since = chrono::Utc::now().timestamp() - WAIT_DAYS * 86_400;
    let mut waiting = conn.prepare(
        "SELECT r.id, r.react, r.in_reply_to, lower(r.from_addr), r.from_name, r.received_at
         FROM messages r
         WHERE r.account_id = ?1 AND r.react IS NOT NULL AND r.reaction = 0
           AND r.in_reply_to IS NOT NULL AND r.indexed_at > ?2",
    )?;
    let letters = waiting
        .query_map(params![account_id, since], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut placed = 0;
    for (id, emoji, parent, from_addr, from_name, at) in letters {
        // The email reacted to may lie in the mailbox twice:
        // sent to oneself, both in Sent and in the inbox. The icon
        // goes under each copy. We look up by the email's id, which
        // has an index; the plus before the mailbox tells the database not to take
        // the mailbox index instead, which spans all the mail.
        let mut targets = conn.prepare(
            "SELECT id FROM messages
             WHERE message_id = ?2 AND +account_id = ?1 AND id != ?3 AND react IS NULL",
        )?;
        let parent = parent.trim().trim_matches(['<', '>']).to_string();
        let targets = targets
            .query_map(params![account_id, parent, id], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if targets.is_empty() {
            continue;
        }

        for target in targets {
            conn.execute(
                "INSERT INTO reactions (message_id, emoji, from_addr, from_name, at)
                 VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT (message_id, from_addr, emoji) DO NOTHING",
                params![target, emoji, from_addr, from_name, at],
            )?;
        }
        conn.execute("UPDATE messages SET reaction = 1 WHERE id = ?1", params![id])?;
        placed += 1;
    }
    Ok(placed)
}

impl Store {
    /// Icons under emails, grouped: one icon put by
    /// three people is one badge with a three. `own` holds the person's own
    /// addresses: they show which icons are theirs.
    pub fn reactions_of(
        &self,
        ids: &[i64],
        own: &[String],
    ) -> Result<std::collections::HashMap<i64, Vec<Reaction>>> {
        let mut out: std::collections::HashMap<i64, Vec<Reaction>> = Default::default();
        if ids.is_empty() {
            return Ok(out);
        }
        let places = vec!["?"; ids.len()].join(",");

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT message_id, emoji, from_addr, from_name
                 FROM reactions WHERE message_id IN ({places}) ORDER BY at, id"
            ))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(ids.iter()), |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            for (message_id, emoji, from_addr, from_name) in rows {
                let name = if from_name.trim().is_empty() { from_addr.clone() } else { from_name };
                let mine = own.iter().any(|addr| addr.eq_ignore_ascii_case(&from_addr));
                let list = out.entry(message_id).or_default();
                match list.iter_mut().find(|r| r.emoji == emoji) {
                    Some(known) => {
                        known.count += 1;
                        known.who = format!("{}, {name}", known.who);
                        known.mine |= mine;
                    }
                    None => list.push(Reaction { emoji, count: 1, who: name, mine }),
                }
            }
            Ok(out)
        })
    }

    /// Puts an icon under an email, one's own, at once, without waiting for the email
    /// with it to go out and come back as a copy. `false` means one is already there.
    pub fn add_reaction(
        &self,
        message_id: i64,
        emoji: &str,
        from_addr: &str,
        from_name: &str,
    ) -> Result<bool> {
        self.with_conn(|conn| {
            let added = conn.execute(
                "INSERT INTO reactions (message_id, emoji, from_addr, from_name, at)
                 VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT (message_id, from_addr, emoji) DO NOTHING",
                params![message_id, emoji, from_addr.to_lowercase(), from_name, chrono::Utc::now().timestamp()],
            )?;
            Ok(added > 0)
        })
    }

    /// Removes one's own icon: sending the reaction was undone.
    pub fn drop_reaction(&self, account_id: i64, parent: &str, emoji: &str, from_addr: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM reactions
                 WHERE emoji = ?3 AND from_addr = ?4
                   AND message_id IN (SELECT id FROM messages WHERE message_id = ?2 AND +account_id = ?1)",
                params![account_id, parent.trim().trim_matches(['<', '>']), emoji, from_addr.to_lowercase()],
            )?;
            Ok(())
        })
    }

    /// How many icons the person has already put under this email.
    pub fn own_reactions(&self, message_id: i64, from_addr: &str) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM reactions WHERE message_id = ?1 AND from_addr = ?2",
                params![message_id, from_addr.to_lowercase()],
                |row| row.get(0),
            )?)
        })
    }

    /// Places reactions that were waiting for their emails, across all mailboxes.
    pub fn adopt_reactions(&self) -> Result<usize> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT account_id FROM messages WHERE react IS NOT NULL AND reaction = 0",
            )?;
            let accounts = stmt
                .query_map([], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut placed = 0;
            for account in accounts {
                placed += adopt(conn, account)?;
            }
            Ok(placed)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::messages::NewMessage;
    use crate::store::models::{FolderRole, Role, Security};
    use crate::store::users::NewAccount;

    /// A mailbox with settings that lead nowhere.
    fn mailbox(store: &Store, user: i64, email: &str) -> i64 {
        store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: email.into(),
                    email: email.into(),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: email.into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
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

    fn stand() -> (Store, i64, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let account = mailbox(&store, user, "derek@fornax.test");
        let inbox = store.upsert_folder(account, "INBOX", "INBOX", "/", Some(FolderRole::Inbox), true, Some(1)).unwrap().0;
        let sent = store.upsert_folder(account, "Sent", "Sent", "/", Some(FolderRole::Sent), true, Some(1)).unwrap().0;
        (store, account, inbox, sent)
    }

    fn letter(account: i64, folder: i64, uid: u32, id: &str, from: &str) -> NewMessage {
        NewMessage {
            account_id: account,
            folder_id: folder,
            uid,
            subject: format!("email {uid}"),
            from_addr: from.into(),
            from_name: "Tom".into(),
            received_at: chrono::Utc::now().timestamp() - 100 + i64::from(uid),
            message_id: Some(id.into()),
            ..NewMessage::default()
        }
    }

    fn reaction(account: i64, folder: i64, uid: u32, to: &str, emoji: &str, from: &str) -> NewMessage {
        NewMessage {
            in_reply_to: Some(to.into()),
            react: Some(emoji.into()),
            ..letter(account, folder, uid, &format!("r{uid}@partner.test"), from)
        }
    }

    fn hidden(store: &Store, id: i64) -> bool {
        store
            .with_conn(|conn| Ok(conn.query_row("SELECT reaction FROM messages WHERE id = ?1", [id], |r| r.get::<_, i64>(0))?))
            .unwrap()
            == 1
    }

    #[test]
    fn a_reaction_goes_under_the_email_and_leaves_the_list() {
        let (store, account, inbox, sent) = stand();
        let ours = store.upsert_message(&letter(account, sent, 1, "ours@fornax.test", "derek@fornax.test")).unwrap();
        let got = store.upsert_message(&reaction(account, inbox, 2, "ours@fornax.test", "👍", "Tom@Partner.test")).unwrap();

        assert!(hidden(&store, got), "the reaction email is hidden");
        let under = store.reactions_of(&[ours], &["derek@fornax.test".into()]).unwrap();
        assert_eq!(under[&ours], vec![Reaction { emoji: "👍".into(), count: 1, who: "Tom".into(), mine: false }]);

        // The same icon from the same person a second time does not count; from
        // someone else it adds to the same badge.
        store.upsert_message(&reaction(account, inbox, 3, "ours@fornax.test", "👍", "tom@partner.test")).unwrap();
        store.upsert_message(&reaction(account, inbox, 4, "<ours@fornax.test>", "👍", "olga@partner.test")).unwrap();
        store.upsert_message(&reaction(account, inbox, 5, "ours@fornax.test", "🎉", "derek@fornax.test")).unwrap();
        let under = store.reactions_of(&[ours], &["derek@fornax.test".into()]).unwrap();
        assert_eq!(under[&ours].len(), 2);
        assert_eq!((under[&ours][0].emoji.as_str(), under[&ours][0].count, under[&ours][0].mine), ("👍", 2, false));
        assert_eq!((under[&ours][1].emoji.as_str(), under[&ours][1].count, under[&ours][1].mine), ("🎉", 1, true));
        assert_eq!(store.own_reactions(ours, "Derek@fornax.test").unwrap(), 1);

        // Only one's own and only the named icon can be removed.
        store.drop_reaction(account, "ours@fornax.test", "🎉", "derek@fornax.test").unwrap();
        let under = store.reactions_of(&[ours], &[]).unwrap();
        assert_eq!(under[&ours].len(), 1);
    }

    #[test]
    fn a_reaction_waits_for_an_email_that_arrives_later() {
        let (store, account, inbox, sent) = stand();
        // The email reacted to is not here yet: the reaction stays an email.
        let early = store.upsert_message(&reaction(account, inbox, 1, "later@fornax.test", "🙏", "tom@partner.test")).unwrap();
        assert!(!hidden(&store, early));
        assert_eq!(store.adopt_reactions().unwrap(), 0);

        // Another email arrived: nothing changes; the right one arrived: it is placed.
        store.upsert_message(&letter(account, inbox, 2, "other@partner.test", "olga@partner.test")).unwrap();
        assert!(!hidden(&store, early));
        let ours = store.upsert_message(&letter(account, sent, 3, "later@fornax.test", "derek@fornax.test")).unwrap();
        assert!(hidden(&store, early));
        assert_eq!(store.reactions_of(&[ours], &[]).unwrap()[&ours][0].emoji, "🙏");
    }

    #[test]
    fn an_old_dated_reaction_still_waits_but_one_lying_here_too_long_stops() {
        let (store, account, inbox, sent) = stand();
        // A three-year-old archive was migrated today: the reaction is dated
        // in the past but appeared here just now, and it will wait for its email.
        let mut old = reaction(account, inbox, 1, "old@fornax.test", "👍", "tom@partner.test");
        old.received_at = 1_600_000_000;
        let old = store.upsert_message(&old).unwrap();
        let mut target = letter(account, sent, 2, "old@fornax.test", "derek@fornax.test");
        target.received_at = 1_599_000_000;
        store.upsert_message(&target).unwrap();
        assert!(hidden(&store, old));

        // A reaction that lay here longer than the term no longer waits for its email.
        let stale = store.upsert_message(&reaction(account, inbox, 3, "never@fornax.test", "🎉", "tom@partner.test")).unwrap();
        store
            .with_conn(|conn| {
                conn.execute("UPDATE messages SET indexed_at = indexed_at - ?1 WHERE id = ?2", params![(WAIT_DAYS + 1) * 86_400, stale])?;
                Ok(())
            })
            .unwrap();
        store.upsert_message(&letter(account, sent, 4, "never@fornax.test", "derek@fornax.test")).unwrap();
        assert!(!hidden(&store, stale));
    }

    #[test]
    fn a_reaction_to_an_email_of_another_mailbox_is_not_placed() {
        let (store, account, inbox, _) = stand();
        let other_user = store.create_user("guest", "long-enough-pass", Role::User).unwrap();
        let other = mailbox(&store, other_user, "guest@other.test");
        let their_inbox = store.upsert_folder(other, "INBOX", "INBOX", "/", Some(FolderRole::Inbox), true, Some(1)).unwrap().0;

        // An email with the same id lies in someone else's mailbox: a reaction
        // that came to ours must not go under it.
        let theirs = store.upsert_message(&letter(other, their_inbox, 1, "same@partner.test", "tom@partner.test")).unwrap();
        let got = store.upsert_message(&reaction(account, inbox, 2, "same@partner.test", "👍", "tom@partner.test")).unwrap();
        assert!(!hidden(&store, got));
        assert!(store.reactions_of(&[theirs], &[]).unwrap().is_empty());
    }

    #[test]
    fn a_reaction_does_not_go_under_another_reaction() {
        let (store, account, inbox, _) = stand();
        // A reaction email with its own id, and a second one "on it".
        let first = store.upsert_message(&reaction(account, inbox, 1, "no-such@x.test", "👍", "tom@partner.test")).unwrap();
        let second = store.upsert_message(&reaction(account, inbox, 2, "r1@partner.test", "🎉", "olga@partner.test")).unwrap();
        assert!(!hidden(&store, first) && !hidden(&store, second));
        assert!(store.reactions_of(&[first], &[]).unwrap().is_empty());
    }
}

