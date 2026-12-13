// SPDX-License-Identifier: AGPL-3.0-only
//! Shared work on a mailbox: who took an email and what the team said about it.
//!
//! Everything is tied to an email by its id (Message-ID) within the mailbox,
//! the "anchor". The email's row in the index does not fit for this: move
//! the email to the archive and the row is new, while the assignment must stay. On screen
//! the assignment and the discussion belong to the whole conversation: it has as many anchors
//! as it has emails, and any of them will do.

use std::collections::HashMap;

use anyhow::Result;
use rusqlite::{OptionalExtension, params, params_from_iter};

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// How many characters we take into one discussion note.
pub const COMMENT_MAX: usize = 4000;

/// Whom a conversation is assigned to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub user_id: i64,
    pub login: String,
    pub by_user: i64,
    pub created_at: i64,
}

/// A discussion note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub id: i64,
    pub user_id: i64,
    pub author: String,
    pub body: String,
    pub created_at: i64,
}

/// A conversation as shared work knows it: the mailbox and the ids of its emails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Talk {
    pub account_id: i64,
    /// The id of the email on which the person pressed the button: we write to it.
    pub anchor: String,
    /// The ids of all the conversation's emails: we read by any of them.
    pub anchors: Vec<String>,
}

/// A person with access to a mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mate {
    pub id: i64,
    pub login: String,
    /// Whether they may reply from the mailbox: an email is not assigned to a reader.
    pub can_write: bool,
}

/// The condition "email `m` has an assignment or a note".
const TEAM_MARKED: &str = "(EXISTS (SELECT 1 FROM assignments a WHERE a.account_id = m.account_id AND a.anchor = m.message_id)
      OR EXISTS (SELECT 1 FROM comments c WHERE c.account_id = m.account_id AND c.anchor = m.message_id))";

fn marks(count: usize) -> String {
    vec!["?"; count].join(",")
}

impl Store {
    /// The email's conversation, if the person has access to the mailbox. `None` means the email
    /// does not exist, belongs to someone else or has no id (there is nothing to assign it to).
    pub fn talk_of(&self, user_id: i64, message_id: i64) -> Result<Option<Talk>> {
        self.with_conn(|conn| {
            let found: Option<(i64, Option<String>, Option<i64>)> = conn
                .query_row(
                    "SELECT m.account_id, m.message_id, m.thread_id
                     FROM messages m
                     JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                     WHERE m.id = ?2",
                    params![user_id, message_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((account_id, Some(anchor), thread)) = found else {
                return Ok(None);
            };
            // The anchor is the id exactly as recorded: joins go by it.
            if anchor.trim().is_empty() {
                return Ok(None);
            }
            let mut anchors: Vec<String> = match thread {
                Some(thread) => {
                    let mut stmt = conn.prepare(
                        "SELECT DISTINCT message_id FROM messages
                         WHERE account_id = ?1 AND thread_id = ?2 AND message_id IS NOT NULL AND message_id != ''",
                    )?;
                    let rows = stmt.query_map(params![account_id, thread], |row| row.get(0))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                }
                None => Vec::new(),
            };
            if !anchors.contains(&anchor) {
                anchors.push(anchor.clone());
            }
            Ok(Some(Talk { account_id, anchor, anchors }))
        })
    }

    /// A mailbox's own people, active ones, by name. The mailbox is shared when there is
    /// more than one.
    pub fn teammates(&self, account_id: i64) -> Result<Vec<Mate>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT u.id, u.login, a.level IN ('work', 'manage')
                 FROM account_access a JOIN users u ON u.id = a.user_id
                 WHERE a.account_id = ?1 AND u.is_active = 1
                 ORDER BY u.login",
            )?;
            let rows = stmt.query_map(params![account_id], |row| Ok(Mate { id: row.get(0)?, login: row.get(1)?, can_write: row.get(2)? }))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // ── Assignment ──────────────────────────────────────────────────────

    /// Assigns a conversation to a person. The previous assignment, on whichever of its
    /// emails it stood, is removed: a conversation has one taker.
    pub fn assign(&self, talk: &Talk, user_id: i64, by_user: i64) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut values: Vec<rusqlite::types::Value> = vec![talk.account_id.into()];
            values.extend(talk.anchors.iter().map(|anchor| anchor.clone().into()));
            tx.execute(
                &format!("DELETE FROM assignments WHERE account_id = ? AND anchor IN ({})", marks(talk.anchors.len())),
                params_from_iter(values),
            )?;
            tx.execute(
                "INSERT INTO assignments (account_id, anchor, user_id, by_user, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![talk.account_id, talk.anchor, user_id, by_user, now()],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Removes the assignment from a conversation. `false` means there was none.
    pub fn unassign(&self, talk: &Talk) -> Result<bool> {
        self.with_conn(|conn| {
            let mut values: Vec<rusqlite::types::Value> = vec![talk.account_id.into()];
            values.extend(talk.anchors.iter().map(|anchor| anchor.clone().into()));
            Ok(conn.execute(
                &format!("DELETE FROM assignments WHERE account_id = ? AND anchor IN ({})", marks(talk.anchors.len())),
                params_from_iter(values),
            )? > 0)
        })
    }

    /// Whom a conversation is assigned to. An assignee who was disabled does not
    /// count: the email belongs to nobody again. (Whoever lost access or the right
    /// to reply loses assignments at once; see `drop_assignments`.)
    pub fn assignment_of(&self, talk: &Talk) -> Result<Option<Assignment>> {
        self.with_conn(|conn| {
            let mut values: Vec<rusqlite::types::Value> = vec![talk.account_id.into()];
            values.extend(talk.anchors.iter().map(|anchor| anchor.clone().into()));
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT a.user_id, u.login, a.by_user, a.created_at
                         FROM assignments a
                         JOIN users u ON u.id = a.user_id AND u.is_active = 1
                         JOIN account_access acc ON acc.account_id = a.account_id AND acc.user_id = a.user_id
                              AND acc.level IN ('work', 'manage')
                         WHERE a.account_id = ? AND a.anchor IN ({})
                         ORDER BY a.created_at DESC, a.id DESC LIMIT 1",
                        marks(talk.anchors.len())
                    ),
                    params_from_iter(values),
                    |row| Ok(Assignment { user_id: row.get(0)?, login: row.get(1)?, by_user: row.get(2)?, created_at: row.get(3)? }),
                )
                .optional()?)
        })
    }

    /// Whom the conversations from a list are assigned to: thread id → person. For
    /// email list rows, with one query per page.
    pub fn assignees(&self, threads: &[i64]) -> Result<HashMap<i64, (i64, String)>> {
        if threads.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT m.thread_id, a.user_id, u.login
                 FROM messages m
                 JOIN assignments a ON a.account_id = m.account_id AND a.anchor = m.message_id
                 JOIN users u ON u.id = a.user_id AND u.is_active = 1
                 JOIN account_access acc ON acc.account_id = a.account_id AND acc.user_id = a.user_id
                      AND acc.level IN ('work', 'manage')
                 WHERE m.thread_id IN ({})
                 ORDER BY a.created_at, a.id",
                marks(threads.len())
            ))?;
            let rows = stmt.query_map(params_from_iter(threads.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, (row.get::<_, i64>(1)?, row.get::<_, String>(2)?)))
            })?;
            // A later assignment overrides an earlier one: that is the selection order.
            Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
        })
    }

    /// The person no longer replies from the mailbox (access taken away or left
    /// read-only): their assignments in this mailbox are removed. Otherwise they
    /// would pop up a month later when access is returned, on emails that
    /// were long dealt with without them.
    pub fn drop_assignments(conn: &rusqlite::Connection, account_id: i64, user_id: i64) -> rusqlite::Result<usize> {
        conn.execute("DELETE FROM assignments WHERE account_id = ?1 AND user_id = ?2", params![account_id, user_id])
    }

    /// How many conversations are assigned to the person and not yet dealt with, for
    /// the counter in the navigation. The condition is the same as for the "Assigned to me" list
    /// (`Scope::Assigned`), but the selection is its own: the counter is drawn on every
    /// page, and it must start from the assignments (there are a handful of them), not from
    /// all of the person's emails. A test checks that the number and the list agree.
    pub fn assigned_count(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM (
                     SELECT DISTINCT am.thread_id AS thread
                     FROM assignments a
                     JOIN messages am ON am.message_id = a.anchor AND am.account_id = a.account_id
                     WHERE a.user_id = ?1) t
                 WHERE EXISTS (
                     SELECT 1 FROM messages m
                     JOIN folders f ON f.id = m.folder_id
                     JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                     WHERE m.thread_id = t.thread AND m.reaction = 0
                       AND coalesce(f.role, '') NOT IN ('trash', 'junk', 'drafts', 'archive', 'sent'))",
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }

    /// Whether the person has a shared mailbox: one someone else also
    /// has access to. Without one there is nobody to assign to and nobody to discuss with.
    pub fn works_in_team(&self, user_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM account_access mine
                     JOIN account_access theirs ON theirs.account_id = mine.account_id AND theirs.user_id != mine.user_id
                     JOIN users u ON u.id = theirs.user_id AND u.is_active = 1
                     WHERE mine.user_id = ?1)",
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }

    /// Whether the person has a mailbox where emails get assigned: they may reply
    /// from it themselves, and there is at least one more such person. Where only one replies,
    /// there is nobody to assign to, and the "Assigned to me" item would always be empty.
    pub fn assigns_somewhere(&self, user_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM account_access mine
                     JOIN account_access theirs ON theirs.account_id = mine.account_id AND theirs.user_id != mine.user_id
                          AND theirs.level IN ('work', 'manage')
                     JOIN users u ON u.id = theirs.user_id AND u.is_active = 1
                     WHERE mine.user_id = ?1 AND mine.level IN ('work', 'manage'))",
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }

    // ── Emails erased for good ──────────────────────────────────────────

    /// The ids of emails that have something attached: an assignment or a note.
    /// Asked before emails are erased for good: after that there is
    /// nowhere to take the ids from.
    pub fn team_anchors_of(&self, ids: &[i64]) -> Result<Vec<(i64, String)>> {
        let mut found = Vec::new();
        self.with_conn(|conn| {
            for part in ids.chunks(500) {
                let mut stmt = conn.prepare(&format!(
                    "SELECT DISTINCT m.account_id, m.message_id FROM messages m
                     WHERE m.id IN ({}) AND m.message_id IS NOT NULL AND {TEAM_MARKED}",
                    marks(part.len())
                ))?;
                let rows = stmt.query_map(params_from_iter(part.iter()), |row| Ok((row.get(0)?, row.get(1)?)))?;
                found.extend(rows.collect::<rusqlite::Result<Vec<(i64, String)>>>()?);
            }
            Ok(())
        })?;
        Ok(found)
    }

    /// The same for all emails of a folder: it is emptied whole.
    pub fn team_anchors_in_folder(&self, folder_id: i64) -> Result<Vec<(i64, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT DISTINCT m.account_id, m.message_id FROM messages m
                 WHERE m.folder_id = ?1 AND m.message_id IS NOT NULL AND {TEAM_MARKED}"
            ))?;
            let rows = stmt.query_map(params![folder_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The emails were erased for good: the assignment and notes go with them: what
    /// the person destroyed must not outlive it in our database. A copy of the
    /// email in another folder keeps them in place.
    ///
    /// Only for emails erased here and on purpose. An email that disappeared from
    /// the server by itself may have moved to a folder we do not sync, and
    /// its notes will still be useful when someone replies to it.
    pub fn drop_team_of_gone(&self, anchors: &[(i64, String)]) -> Result<usize> {
        if anchors.is_empty() {
            return Ok(0);
        }
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut gone = 0usize;
            for (account_id, anchor) in anchors {
                let left: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM messages WHERE message_id = ?2 AND account_id = ?1)",
                    params![account_id, anchor],
                    |row| row.get(0),
                )?;
                if left {
                    continue;
                }
                gone += tx.execute("DELETE FROM assignments WHERE account_id = ?1 AND anchor = ?2", params![account_id, anchor])?;
                gone += tx.execute("DELETE FROM comments WHERE account_id = ?1 AND anchor = ?2", params![account_id, anchor])?;
            }
            tx.commit()?;
            Ok(gone)
        })
    }

    // ── Discussion ──────────────────────────────────────────────────────

    /// Adds a note to a conversation's discussion.
    pub fn add_comment(&self, talk: &Talk, user_id: i64, author: &str, body: &str) -> Result<i64> {
        let body: String = body.trim().chars().take(COMMENT_MAX).collect();
        anyhow::ensure!(!body.is_empty(), crate::i18n::told("told_comment_empty"));
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO comments (account_id, anchor, user_id, author, body, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![talk.account_id, talk.anchor, user_id, author, body, now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// A conversation's discussion, in order.
    pub fn comments_of(&self, talk: &Talk) -> Result<Vec<Comment>> {
        self.with_conn(|conn| {
            let mut values: Vec<rusqlite::types::Value> = vec![talk.account_id.into()];
            values.extend(talk.anchors.iter().map(|anchor| anchor.clone().into()));
            let mut stmt = conn.prepare(&format!(
                "SELECT id, user_id, author, body, created_at FROM comments
                 WHERE account_id = ? AND anchor IN ({}) ORDER BY created_at, id",
                marks(talk.anchors.len())
            ))?;
            let rows = stmt.query_map(params_from_iter(values), |row| {
                Ok(Comment { id: row.get(0)?, user_id: row.get(1)?, author: row.get(2)?, body: row.get(3)?, created_at: row.get(4)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Removes a note, and only from this conversation. Everyone removes their own;
    /// someone else's (`any`) is removed by whoever manages the mailbox: otherwise the notes of an employee
    /// who left would stay forever.
    pub fn drop_comment(&self, talk: &Talk, user_id: i64, comment_id: i64, any: bool) -> Result<bool> {
        self.with_conn(|conn| {
            let mut values: Vec<rusqlite::types::Value> = vec![comment_id.into(), any.into(), user_id.into(), talk.account_id.into()];
            values.extend(talk.anchors.iter().map(|anchor| anchor.clone().into()));
            Ok(conn.execute(
                &format!(
                    "DELETE FROM comments WHERE id = ? AND (? OR user_id = ?) AND account_id = ? AND anchor IN ({})",
                    marks(talk.anchors.len())
                ),
                params_from_iter(values),
            )? > 0)
        })
    }

    /// In how many notes each conversation from a list is discussed: thread
    /// id → number. For the badge in the email row.
    pub fn comment_counts(&self, threads: &[i64]) -> Result<HashMap<i64, i64>> {
        if threads.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT thread, count(*) FROM (
                     SELECT DISTINCT c.id, m.thread_id AS thread
                     FROM messages m
                     JOIN comments c ON c.account_id = m.account_id AND c.anchor = m.message_id
                     WHERE m.thread_id IN ({}))
                 GROUP BY thread",
                marks(threads.len())
            ))?;
            let rows = stmt.query_map(params_from_iter(threads.iter()), |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::messages::{ListQuery, NewMessage, Scope};
    use crate::store::models::{FolderRole, Role, Security};
    use crate::store::users::NewAccount;

    /// A shared mailbox: two reply, a third only reads, a fourth is an outsider.
    struct Stand {
        store: Store,
        derek: i64,
        olga: i64,
        reader: i64,
        stranger: i64,
        account: i64,
        inbox: i64,
        archive: i64,
        trash: i64,
        sent: i64,
        /// A custom folder is not the archive: an email in it is still being worked on.
        clients: i64,
    }

    fn stand() -> Stand {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();
        let reader = store.create_user("reader", "long-enough-pass", Role::User).unwrap();
        let stranger = store.create_user("stranger", "long-enough-pass", Role::User).unwrap();
        let account = store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &NewAccount {
                    user_id: derek,
                    label: "info".into(),
                    email: "info@fornax.test".into(),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: "info".into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: "info".into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap();
        store.grant_access(account, olga, "work").unwrap();
        store.grant_access(account, reader, "read").unwrap();
        let folder = |path: &str, role: Option<FolderRole>| store.upsert_folder(account, path, path, "/", role, true, Some(1)).unwrap().0;
        let (inbox, archive, trash) = (folder("INBOX", Some(FolderRole::Inbox)), folder("Archive", Some(FolderRole::Archive)), folder("Trash", Some(FolderRole::Trash)));
        let (sent, clients) = (folder("Sent", Some(FolderRole::Sent)), folder("Clients", None));
        Stand { store, derek, olga, reader, stranger, account, inbox, archive, trash, sent, clients }
    }

    impl Stand {
        /// An email in a folder. `parent` is the id of the email it replies to.
        fn letter(&self, folder: i64, uid: u32, number: &str, parent: Option<&str>) -> i64 {
            self.store
                .upsert_message(&NewMessage {
                    account_id: self.account,
                    folder_id: folder,
                    uid,
                    subject: format!("Email {number}"),
                    from_addr: "tom@becker.test".into(),
                    received_at: 1_700_000_000 + i64::from(uid),
                    message_id: Some(number.to_string()),
                    in_reply_to: parent.map(str::to_string),
                    ..NewMessage::default()
                })
                .unwrap()
        }

        fn talk(&self, user: i64, message: i64) -> Talk {
            self.store.talk_of(user, message).unwrap().expect("the email's conversation")
        }

        fn mine(&self, user: i64) -> Vec<i64> {
            let query = ListQuery { scope: Scope::Assigned, ..Default::default() };
            let rows = self.store.list(user, &query, 50, 0).unwrap();
            assert_eq!(rows.len() as i64, self.store.count(user, &query).unwrap(), "the list and its number agree");
            rows.iter().map(|m| m.id).collect()
        }
    }

    #[test]
    fn the_persons_language_is_remembered_for_background_notifications() {
        let s = stand();
        // By default the installation's language; a recorded one is what is recorded.
        assert_eq!(s.store.locale_of(s.olga), crate::i18n::FALLBACK);
        s.store.set_locale(s.olga, "en").unwrap();
        assert_eq!((s.store.locale_of(s.olga), s.store.locale_of(s.derek)), ("en", crate::i18n::FALLBACK));
        // A language we do not have and a person who does not exist get the installation's language.
        s.store.set_locale(s.olga, "tlh").unwrap();
        assert_eq!((s.store.locale_of(s.olga), s.store.locale_of(999_999)), (crate::i18n::FALLBACK, crate::i18n::FALLBACK));
    }

    #[test]
    fn a_mailboxs_own_people_and_where_assigning_happens_at_all() {
        let s = stand();
        let mates = s.store.teammates(s.account).unwrap();
        assert_eq!(
            mates.iter().map(|m| (m.login.as_str(), m.can_write)).collect::<Vec<_>>(),
            vec![("derek", true), ("olga", true), ("reader", false)]
        );
        // Assigning happens where at least two reply; a reader has nothing to be assigned.
        assert!(s.store.assigns_somewhere(s.derek).unwrap() && s.store.assigns_somewhere(s.olga).unwrap());
        assert!(!s.store.assigns_somewhere(s.reader).unwrap() && !s.store.assigns_somewhere(s.stranger).unwrap());
        // All three have a shared mailbox; an outsider does not.
        assert!(s.store.works_in_team(s.reader).unwrap() && s.store.works_in_team(s.derek).unwrap());
        assert!(!s.store.works_in_team(s.stranger).unwrap());

        // The person was disabled: they are no longer one of us; one replier is left: nobody to assign to.
        s.store.with_conn(|conn| Ok(conn.execute("UPDATE users SET is_active = 0 WHERE id = ?1", [s.olga])?)).unwrap();
        assert_eq!(s.store.teammates(s.account).unwrap().len(), 2);
        assert!(!s.store.assigns_somewhere(s.derek).unwrap());
        assert!(s.store.works_in_team(s.derek).unwrap(), "the reader is still there");
    }

    #[test]
    fn an_assignment_holds_on_to_the_conversation_not_the_email_row() {
        let s = stand();
        let first = s.letter(s.inbox, 1, "a@becker.test", None);
        let reply = s.letter(s.inbox, 2, "b@becker.test", Some("a@becker.test"));
        let other = s.letter(s.inbox, 3, "z@becker.test", None);

        // An outsider does not see the email at all; one of us sees the whole conversation.
        assert!(s.store.talk_of(s.stranger, first).unwrap().is_none());
        let talk = s.talk(s.derek, reply);
        assert_eq!(talk.anchor, "b@becker.test");
        let mut anchors = talk.anchors.clone();
        anchors.sort();
        assert_eq!(anchors, vec!["a@becker.test", "b@becker.test"]);
        assert!(s.store.assignment_of(&talk).unwrap().is_none());

        // Derek assigned it to Olga from a reply: visible from any email of the conversation.
        s.store.assign(&talk, s.olga, s.derek).unwrap();
        let seen = s.store.assignment_of(&s.talk(s.olga, first)).unwrap().unwrap();
        assert_eq!((seen.user_id, seen.login.as_str(), seen.by_user), (s.olga, "olga", s.derek));
        assert!(s.store.assignment_of(&s.talk(s.derek, other)).unwrap().is_none(), "the neighbouring conversation belongs to nobody");
        // In the list, one row per conversation; Derek's list is empty.
        assert_eq!((s.mine(s.olga), s.store.assigned_count(s.olga).unwrap()), (vec![reply], 1));
        assert_eq!((s.mine(s.derek), s.store.assigned_count(s.derek).unwrap()), (Vec::new(), 0));
        let threads: Vec<i64> = vec![first, other];
        let who = s.store.assignees(&threads).unwrap();
        assert_eq!((who.get(&first), who.get(&other)), (Some(&(s.olga, "olga".to_string())), None));

        // Reassigned from another email of the same conversation: there is one taker.
        s.store.assign(&s.talk(s.derek, first), s.derek, s.olga).unwrap();
        assert_eq!(s.store.assignment_of(&talk).unwrap().unwrap().user_id, s.derek);
        assert_eq!((s.store.assigned_count(s.olga).unwrap(), s.store.assigned_count(s.derek).unwrap()), (0, 1));

        // The email was moved to a custom folder: the row in the index is new, the email's
        // id is the same: the assignment is in place, and the email is still being worked on.
        s.store.forget_messages(&[first, reply]).unwrap();
        let moved = s.letter(s.clients, 1, "a@becker.test", None);
        let moved_reply = s.letter(s.clients, 2, "b@becker.test", Some("a@becker.test"));
        assert_eq!(s.store.assignment_of(&s.talk(s.olga, moved)).unwrap().unwrap().user_id, s.derek);
        assert_eq!((s.mine(s.derek), s.store.assigned_count(s.derek).unwrap()), (vec![moved_reply], 1));

        // Replied and archived: the job is done: the conversation left "Assigned to me",
        // and who handled it is still visible on the email.
        s.letter(s.sent, 1, "c@fornax.test", Some("b@becker.test"));
        s.store.forget_messages(&[moved, moved_reply]).unwrap();
        let done = s.letter(s.archive, 1, "a@becker.test", None);
        s.letter(s.archive, 2, "b@becker.test", Some("a@becker.test"));
        assert_eq!((s.mine(s.derek), s.store.assigned_count(s.derek).unwrap()), (Vec::new(), 0));
        assert_eq!(s.store.assignment_of(&s.talk(s.olga, done)).unwrap().unwrap().user_id, s.derek);
        // Tom replied again: the conversation came back to whoever handled it.
        let again = s.letter(s.inbox, 7, "d@becker.test", Some("c@fornax.test"));
        assert_eq!((s.mine(s.derek), s.store.assigned_count(s.derek).unwrap()), (vec![again], 1));
        assert_eq!(s.store.assignees(&[done]).unwrap().get(&done), Some(&(s.derek, "derek".to_string())));
        // Nobody waits for an email in the trash any more.
        s.store.forget_messages(&[again]).unwrap();
        s.letter(s.trash, 1, "d@becker.test", Some("c@fornax.test"));
        assert_eq!((s.mine(s.derek), s.store.assigned_count(s.derek).unwrap()), (Vec::new(), 0));

        // Released: there is no assignment; there is nothing to release a second time.
        let gone = s.letter(s.inbox, 9, "e@becker.test", Some("d@becker.test"));
        assert!(s.store.unassign(&s.talk(s.derek, gone)).unwrap());
        assert!(!s.store.unassign(&s.talk(s.derek, gone)).unwrap());

        // The assignee was disabled: the email belongs to nobody; enabled again: theirs again.
        let talk = s.talk(s.derek, other);
        s.store.assign(&talk, s.olga, s.derek).unwrap();
        let active = |on: i64| s.store.with_conn(|conn| Ok(conn.execute("UPDATE users SET is_active = ?1 WHERE id = ?2", [on, s.olga])?)).unwrap();
        active(0);
        assert!(s.store.assignment_of(&talk).unwrap().is_none());
        assert!(s.store.assignees(&[other]).unwrap().is_empty());
        active(1);
        assert_eq!(s.store.assignment_of(&talk).unwrap().unwrap().user_id, s.olga);

        // Left read-only: they may not reply, the assignment is removed
        // for good: it does not pop up when the right comes back.
        s.store.grant_access(s.account, s.olga, "read").unwrap();
        assert!(s.store.assignment_of(&talk).unwrap().is_none());
        assert_eq!(s.store.assigned_count(s.olga).unwrap(), 0);
        s.store.grant_access(s.account, s.olga, "work").unwrap();
        assert!(s.store.assignment_of(&talk).unwrap().is_none());

        // The assignee lost access to the mailbox: the email belongs to nobody again, also
        // for good.
        s.store.assign(&talk, s.olga, s.derek).unwrap();
        s.store.revoke_access(s.account, s.olga).unwrap();
        assert!(s.store.assignment_of(&talk).unwrap().is_none());
        assert!(s.store.assignees(&[other]).unwrap().is_empty());
        assert_eq!((s.mine(s.olga), s.store.assigned_count(s.olga).unwrap()), (Vec::new(), 0));
        s.store.grant_access(s.account, s.olga, "work").unwrap();
        assert!(s.store.assignment_of(&talk).unwrap().is_none());
        assert_eq!(s.store.assigned_count(s.olga).unwrap(), 0);
    }

    #[test]
    fn the_discussion_goes_in_order_and_only_ones_own_is_removed() {
        let s = stand();
        let first = s.letter(s.inbox, 1, "a@becker.test", None);
        let reply = s.letter(s.inbox, 2, "b@becker.test", Some("a@becker.test"));
        let other = s.letter(s.inbox, 3, "z@becker.test", None);
        let talk = s.talk(s.derek, first);

        assert!(s.store.add_comment(&talk, s.derek, "Derek", "   ").is_err(), "an empty note is not written");
        let one = s.store.add_comment(&talk, s.derek, "Derek", " Tom asks for the price list by Friday. ").unwrap();
        // A reader takes part in the discussion too, and writes from the second email.
        let two = s.store.add_comment(&s.talk(s.reader, reply), s.reader, "Reader", "The price list is in the shared folder.").unwrap();
        let long = "ü".repeat(COMMENT_MAX + 500);
        s.store.add_comment(&talk, s.olga, "Olga", &long).unwrap();

        let all = s.store.comments_of(&s.talk(s.olga, reply)).unwrap();
        assert_eq!(all.iter().map(|c| c.author.as_str()).collect::<Vec<_>>(), vec!["Derek", "Reader", "Olga"]);
        assert_eq!(all[0].body, "Tom asks for the price list by Friday.");
        assert_eq!(all[2].body.chars().count(), COMMENT_MAX);
        assert!(s.store.comments_of(&s.talk(s.derek, other)).unwrap().is_empty());
        let counts = s.store.comment_counts(&[first, other]).unwrap();
        assert_eq!((counts.get(&first), counts.get(&other)), (Some(&3), None));

        // Someone else's note cannot be removed; one's own can, and only from this conversation.
        assert!(!s.store.drop_comment(&talk, s.olga, one, false).unwrap());
        assert!(!s.store.drop_comment(&s.talk(s.derek, other), s.derek, one, false).unwrap());
        assert!(!s.store.drop_comment(&s.talk(s.derek, other), s.derek, one, true).unwrap(), "even the manager only from this one");
        assert!(s.store.drop_comment(&talk, s.derek, one, false).unwrap());
        assert_eq!(s.store.comments_of(&talk).unwrap().iter().map(|c| c.id).collect::<Vec<_>>()[0], two);
        // Whoever manages the mailbox removes someone else's too.
        let extra = s.store.add_comment(&talk, s.olga, "Olga", "extra").unwrap();
        assert!(s.store.drop_comment(&talk, s.derek, extra, true).unwrap());
        assert_eq!(s.store.comments_of(&talk).unwrap().len(), 2);

        // The email was erased for good: the notes and the assignment went with it; while
        // its copy in another folder lives, they stay in place.
        let doomed = s.letter(s.trash, 5, "x@becker.test", None);
        let copy = s.letter(s.archive, 5, "x@becker.test", None);
        let kept = s.letter(s.trash, 6, "y@becker.test", None);
        s.store.add_comment(&s.talk(s.derek, doomed), s.derek, "Derek", "on the email that will be erased").unwrap();
        s.store.assign(&s.talk(s.derek, doomed), s.olga, s.derek).unwrap();
        s.store.add_comment(&s.talk(s.derek, kept), s.derek, "Derek", "on the email that will stay").unwrap();
        let marked = s.store.team_anchors_of(&[doomed, other]).unwrap();
        assert_eq!(marked, vec![(s.account, "x@becker.test".to_string())], "the neighbouring email has no notes");
        let mut in_trash = s.store.team_anchors_in_folder(s.trash).unwrap();
        in_trash.sort();
        assert_eq!(in_trash.iter().map(|(_, anchor)| anchor.as_str()).collect::<Vec<_>>(), vec!["x@becker.test", "y@becker.test"]);
        s.store.forget_messages(&[doomed]).unwrap();
        assert_eq!(s.store.drop_team_of_gone(&marked).unwrap(), 0, "the copy in the archive keeps the note");
        assert_eq!(s.store.comments_of(&s.talk(s.derek, copy)).unwrap().len(), 1);
        s.store.forget_messages(&[copy]).unwrap();
        assert_eq!(s.store.drop_team_of_gone(&marked).unwrap(), 2, "the note and the assignment");
        assert_eq!(s.store.comments_of(&s.talk(s.derek, kept)).unwrap().len(), 1, "others are not touched");
        s.store.forget_messages(&[kept]).unwrap();
        s.store.drop_team_of_gone(&in_trash).unwrap();
        assert_eq!(s.store.with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM comments WHERE anchor LIKE '%y@becker%'", [], |row| row.get::<_, i64>(0))?)).unwrap(), 0);

        // The email was moved: the discussion stayed with it.
        s.store.forget_messages(&[first, reply]).unwrap();
        let moved = s.letter(s.archive, 1, "a@becker.test", None);
        s.letter(s.archive, 2, "b@becker.test", Some("a@becker.test"));
        assert_eq!(s.store.comments_of(&s.talk(s.derek, moved)).unwrap().len(), 2);
        assert_eq!(s.store.comment_counts(&[moved]).unwrap().get(&moved), Some(&2));
    }
}
