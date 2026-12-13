// SPDX-License-Identifier: AGPL-3.0-only
//! Drafts.
//!
//! They live in our database, not in the "Drafts" folder on the server. The reason is
//! frequency: autosave fires every few seconds, and every
//! write to IMAP is an APPEND of a whole email plus deleting the previous copy.
//! A hundred rounds per email would turn the folder into a dump.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::Store;

/// What goes with the email besides addresses and text.
///
/// It is stored as one field: the set grows together with the editor, and a column for
/// every checkbox would be a migration for every checkbox.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Extras {
    /// The alias we write on behalf of. Empty means the mailbox address itself.
    pub from_alias: String,
    /// The email whose attachments go together with this one (a forward).
    pub carry_files: i64,
    /// The email that goes as an attachment in full.
    pub attach_message: i64,
    /// In how many days to remind if there is no reply.
    pub await_days: i64,
    pub receipt: bool,
    pub encrypt: bool,
    pub sign: bool,
    /// The email we are replying to: "send and archive" will file it away.
    pub reply_id: i64,
}

impl Extras {
    fn stored(&self) -> String {
        if *self == Self::default() {
            return String::new();
        }
        serde_json::to_string(self).unwrap_or_default()
    }

    /// An unreadable record is like an empty one: losing a checkbox is not as bad
    /// as not opening the draft at all.
    fn read(raw: &str) -> Self {
        serde_json::from_str(raw).unwrap_or_default()
    }
}

/// A file waiting together with a draft, without the content, for display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DraftFile {
    pub id: i64,
    pub name: String,
    pub size: i64,
}

/// The same in full, for sending.
#[derive(Debug, Clone)]
pub struct DraftFileBody {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// An image standing in the draft's text.
#[derive(Debug, Clone)]
pub struct DraftPicture {
    pub cid: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// A draft as it is typed and as it comes back to the editor.
#[derive(Debug, Clone, Default)]
pub struct Draft {
    pub id: i64,
    pub account_id: Option<i64>,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    /// The same email as markup. Empty means the draft was written without formatting.
    pub body_html: String,
    pub in_reply_to: Option<String>,
    pub refs: Option<String>,
    pub updated_at: i64,
    /// Everything else that goes with the email.
    pub extras: Extras,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The draft of an email standing in the send queue: it waits until the email
/// leaves (undo brings exactly it back to the editor), and all this time it is not shown in
/// drafts and does not travel to the server. The email has left: the draft
/// is deleted; the send was undone: the queue record disappeared, and it is visible again.
const HELD: &str = "EXISTS (SELECT 1 FROM outbox o
                            WHERE o.draft_id = drafts.id
                              AND o.status IN ('waiting', 'sending', 'failed'))";

/// The mailbox whose "Drafts" folder holds the copy: the one chosen in the email, and if
/// none is chosen, the first in order. Background work chooses the same way when it
/// puts the copy (`worker::draft_pass`); if they disagreed, the copy would be looked for
/// where it does not lie.
const HOME: &str = "coalesce(drafts.account_id,
                             (SELECT id FROM accounts
                              WHERE user_id = drafts.user_id AND sync_enabled = 1
                              ORDER BY sort_order, id LIMIT 1))";

impl Store {
    /// Creates a draft or updates an existing one.
    ///
    /// Returns its id: the editor puts it into a hidden field and
    /// from then on edits one and the same record instead of breeding a new one on every
    /// key press.
    pub fn save_draft(&self, user_id: i64, draft: &Draft) -> Result<i64> {
        self.with_conn(|conn| {
            // Someone else's draft will not be updated: the condition includes the owner.
            if draft.id > 0 {
                // The email was rewritten to another mailbox: the copy in the previous one's folder
                // is no longer its draft, and it is time to remove it.
                conn.execute(
                    &format!(
                        "INSERT OR IGNORE INTO draft_graves (draft_id, account_id, created_at)
                         SELECT id, {HOME}, ?4 FROM drafts
                         WHERE id = ?1 AND user_id = ?2 AND synced_at IS NOT NULL
                           AND {HOME} IS NOT NULL AND {HOME} IS NOT ?3"
                    ),
                    params![draft.id, user_id, draft.account_id, now()],
                )?;

                let changed = conn.execute(
                    "UPDATE drafts SET account_id = ?1, to_addrs = ?2, cc_addrs = ?3,
                            bcc_addrs = ?4, subject = ?5, body = ?6,
                            in_reply_to = ?7, refs = ?8, updated_at = ?9,
                            body_html = ?12, extras = ?13
                     WHERE id = ?10 AND user_id = ?11",
                    params![
                        draft.account_id,
                        draft.to,
                        draft.cc,
                        draft.bcc,
                        draft.subject,
                        draft.body,
                        draft.in_reply_to,
                        draft.refs,
                        now(),
                        draft.id,
                        user_id,
                        draft.body_html,
                        draft.extras.stored(),
                    ],
                )?;

                if changed == 1 {
                    return Ok(draft.id);
                }
            }

            conn.execute(
                "INSERT INTO drafts (user_id, account_id, to_addrs, cc_addrs, bcc_addrs,
                                     subject, body, in_reply_to, refs, created_at, updated_at,
                                     body_html, extras)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10,?11,?12)",
                params![
                    user_id,
                    draft.account_id,
                    draft.to,
                    draft.cc,
                    draft.bcc,
                    draft.subject,
                    draft.body,
                    draft.in_reply_to,
                    draft.refs,
                    now(),
                    draft.body_html,
                    draft.extras.stored(),
                ],
            )
            .context("cannot save the draft")?;

            Ok(conn.last_insert_rowid())
        })
    }

    pub fn get_draft(&self, user_id: i64, id: i64) -> Result<Option<Draft>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, account_id, to_addrs, cc_addrs, bcc_addrs, subject, body,
                            in_reply_to, refs, updated_at, body_html, extras
                     FROM drafts WHERE id = ?1 AND user_id = ?2",
                    params![id, user_id],
                    row_to_draft,
                )
                .optional()?)
        })
    }

    pub fn list_drafts(&self, user_id: i64) -> Result<Vec<Draft>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                &format!(
                    "SELECT id, account_id, to_addrs, cc_addrs, bcc_addrs, subject, body,
                            in_reply_to, refs, updated_at, body_html, extras
                     FROM drafts WHERE user_id = ?1 AND NOT {HELD} ORDER BY updated_at DESC"
                ),
            )?;
            let rows = stmt.query_map(params![user_id], row_to_draft)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Deletes a draft. If its copy went to the mail server,
    /// records that it must be removed there too.
    pub fn delete_draft(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            bury(&tx, user_id, id)?;
            tx.execute(
                "DELETE FROM drafts WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// The email was queued: the copy of its draft on the server must be
    /// removed, although the draft itself still waits. "Drafts" on a phone must not
    /// hold an email that is already being sent.
    pub fn bury_draft_copy(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| bury(conn, user_id, id))
    }

    /// A draft back from the queue: the timestamp is fresh, and background
    /// work will put it on the server again.
    pub fn touch_draft(&self, user_id: i64, id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE drafts SET updated_at = ?1 WHERE id = ?2 AND user_id = ?3",
                params![now(), id, user_id],
            )? == 1)
        })
    }

    /// Draft copies that must be removed from the server: (draft, mailbox).
    pub fn draft_graves(&self, limit: i64) -> Result<Vec<(i64, i64)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT draft_id, account_id FROM draft_graves ORDER BY created_at LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The copy is removed (or there is nothing left to remove).
    pub fn forget_draft_grave(&self, draft_id: i64, account_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM draft_graves WHERE draft_id = ?1 AND account_id = ?2",
                params![draft_id, account_id],
            )?;
            Ok(())
        })
    }

    /// In whose "Drafts" folder this draft's copy lives now.
    /// `None` means in nobody's: there is no draft, or its email stands in the queue.
    pub fn draft_home(&self, id: i64) -> Result<Option<i64>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {HOME} FROM drafts WHERE id = ?1 AND NOT {HELD}"),
                    params![id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten())
        })
    }

    /// Drafts due to be sent to the server.
    ///
    /// We take only those not touched in the last half minute: while the person
    /// types, there is no point driving the email into IMAP: they will finish it anyway.
    pub fn drafts_to_sync(&self, quiet_for: i64, limit: i64) -> Result<Vec<(i64, Draft)>> {
        let border = now() - quiet_for;

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                &format!(
                    "SELECT user_id, id, account_id, to_addrs, cc_addrs, bcc_addrs, subject, body,
                            in_reply_to, refs, updated_at, body_html, extras
                     FROM drafts
                     WHERE updated_at <= ?1
                       AND (synced_at IS NULL OR synced_at < updated_at)
                       AND NOT {HELD}
                     ORDER BY updated_at
                     LIMIT ?2"
                ),
            )?;
            let rows = stmt.query_map(params![border, limit], |row| {
                let user_id: i64 = row.get(0)?;
                Ok((
                    user_id,
                    Draft {
                        id: row.get(1)?,
                        account_id: row.get(2)?,
                        to: row.get(3)?,
                        cc: row.get(4)?,
                        bcc: row.get(5)?,
                        subject: row.get(6)?,
                        body: row.get(7)?,
                        in_reply_to: row.get(8)?,
                        refs: row.get(9)?,
                        updated_at: row.get(10)?,
                        body_html: row.get(11)?,
                        extras: Extras::read(&row.get::<_, String>(12)?),
                    },
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Marks that a draft went to the server.
    pub fn mark_draft_synced(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE drafts SET synced_at = ?1 WHERE id = ?2",
                params![now(), id],
            )?;
            Ok(())
        })
    }

    /// Drafts without a recipient and subject, together with their mailbox's signature:
    /// (person, draft, text, signature). By them a one-off cleanup finds
    /// those created by just opening the editor.
    pub fn addressless_drafts(&self) -> Result<Vec<(i64, i64, String, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT d.user_id, d.id, d.body, coalesce(a.signature, '')
                 FROM drafts d
                 LEFT JOIN accounts a ON a.id = d.account_id
                 WHERE trim(d.to_addrs) = '' AND trim(d.cc_addrs) = '' AND trim(d.bcc_addrs) = ''
                   AND trim(d.subject) = ''
                   AND NOT EXISTS (SELECT 1 FROM draft_files f WHERE f.draft_id = d.id)
                   AND NOT {}",
                HELD.replace("drafts.id", "d.id")
            ))?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many drafts there are, for the counter in the navigation.
    pub fn count_drafts(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                &format!("SELECT count(*) FROM drafts WHERE user_id = ?1 AND NOT {HELD}"),
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }
}

/// Records that a draft's copy must be removed from the server, if it ever
/// went there.
fn bury(conn: &rusqlite::Connection, user_id: i64, id: i64) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO draft_graves (draft_id, account_id, created_at)
             SELECT id, {HOME}, ?3 FROM drafts
             WHERE id = ?1 AND user_id = ?2 AND synced_at IS NOT NULL AND {HOME} IS NOT NULL"
        ),
        params![id, user_id, now()],
    )?;
    Ok(())
}

fn row_to_draft(row: &rusqlite::Row<'_>) -> rusqlite::Result<Draft> {
    Ok(Draft {
        id: row.get(0)?,
        account_id: row.get(1)?,
        to: row.get(2)?,
        cc: row.get(3)?,
        bcc: row.get(4)?,
        subject: row.get(5)?,
        body: row.get(6)?,
        in_reply_to: row.get(7)?,
        refs: row.get(8)?,
        updated_at: row.get(9)?,
        body_html: row.get(10)?,
        extras: Extras::read(&row.get::<_, String>(11)?),
    })
}

impl Store {
    /// Puts a file next to a draft. Someone else's draft gets a refusal.
    pub fn add_draft_file(
        &self,
        user_id: i64,
        draft_id: i64,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<i64> {
        self.with_conn(|conn| {
            let own: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM drafts WHERE id = ?1 AND user_id = ?2",
                    params![draft_id, user_id],
                    |row| row.get(0),
                )
                .optional()?;
            anyhow::ensure!(own.is_some(), "draft not found");

            conn.execute(
                "INSERT INTO draft_files (draft_id, name, mime, bytes, created_at)
                 VALUES (?1,?2,?3,?4,?5)",
                params![draft_id, name, mime, bytes, now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// A draft's files: names and sizes, for display in the editor.
    /// Images from the text are not included: they are visible in the text itself.
    pub fn draft_files(&self, user_id: i64, draft_id: i64) -> Result<Vec<DraftFile>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT f.id, f.name, length(f.bytes)
                 FROM draft_files f
                 JOIN drafts d ON d.id = f.draft_id AND d.user_id = ?2
                 WHERE f.draft_id = ?1 AND f.cid IS NULL ORDER BY f.id",
            )?;
            let rows = stmt.query_map(params![draft_id, user_id], |row| {
                Ok(DraftFile {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    size: row.get(2)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The same files in full, at the moment of sending.
    pub fn draft_file_bodies(&self, user_id: i64, draft_id: i64) -> Result<Vec<DraftFileBody>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT f.name, f.mime, f.bytes
                 FROM draft_files f
                 JOIN drafts d ON d.id = f.draft_id AND d.user_id = ?2
                 WHERE f.draft_id = ?1 AND f.cid IS NULL ORDER BY f.id",
            )?;
            let rows = stmt.query_map(params![draft_id, user_id], |row| {
                Ok(DraftFileBody {
                    name: row.get(0)?,
                    mime: row.get(1)?,
                    bytes: row.get(2)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Puts an image for the email text next to a draft and returns
    /// the name the markup will refer to it by. Someone else's draft gets a refusal.
    pub fn add_draft_picture(
        &self,
        user_id: i64,
        draft_id: i64,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<String> {
        // The name is random: the page serves the image by it, and guessing someone else's
        // must not be possible even for someone who knows the draft id.
        let cid = uuid::Uuid::new_v4().simple().to_string();
        self.with_conn(|conn| {
            let own: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM drafts WHERE id = ?1 AND user_id = ?2",
                    params![draft_id, user_id],
                    |row| row.get(0),
                )
                .optional()?;
            anyhow::ensure!(own.is_some(), "draft not found");

            conn.execute(
                "INSERT INTO draft_files (draft_id, name, mime, bytes, created_at, cid)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![draft_id, name, mime, bytes, now(), cid],
            )?;
            Ok(cid)
        })
    }

    /// How much a draft's images and files already weigh: so that the next
    /// image does not push the email to a weight at which it will not be accepted.
    pub fn draft_weight(&self, user_id: i64, draft_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT coalesce(sum(length(f.bytes)), 0)
                 FROM draft_files f
                 JOIN drafts d ON d.id = f.draft_id AND d.user_id = ?2
                 WHERE f.draft_id = ?1",
                params![draft_id, user_id],
                |row| row.get(0),
            )?)
        })
    }

    /// An image by name, to show it in the editor. Only one's own.
    pub fn draft_picture(&self, user_id: i64, cid: &str) -> Result<Option<DraftPicture>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT f.cid, f.mime, f.bytes
                     FROM draft_files f
                     JOIN drafts d ON d.id = f.draft_id AND d.user_id = ?2
                     WHERE f.cid = ?1",
                    params![cid, user_id],
                    |row| {
                        Ok(DraftPicture {
                            cid: row.get(0)?,
                            mime: row.get(1)?,
                            bytes: row.get(2)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// A draft's images regardless of the owner, for background work
    /// that puts the draft's copy on the mail server.
    pub fn draft_pictures_of(&self, draft_id: i64) -> Result<Vec<DraftPicture>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT cid, mime, bytes FROM draft_files
                 WHERE draft_id = ?1 AND cid IS NOT NULL ORDER BY id",
            )?;
            let rows = stmt.query_map(params![draft_id], |row| {
                Ok(DraftPicture {
                    cid: row.get(0)?,
                    mime: row.get(1)?,
                    bytes: row.get(2)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// All of a draft's images, at the moment of sending.
    pub fn draft_pictures(&self, user_id: i64, draft_id: i64) -> Result<Vec<DraftPicture>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT f.cid, f.mime, f.bytes
                 FROM draft_files f
                 JOIN drafts d ON d.id = f.draft_id AND d.user_id = ?2
                 WHERE f.draft_id = ?1 AND f.cid IS NOT NULL ORDER BY f.id",
            )?;
            let rows = stmt.query_map(params![draft_id, user_id], |row| {
                Ok(DraftPicture {
                    cid: row.get(0)?,
                    mime: row.get(1)?,
                    bytes: row.get(2)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Removes a file from a draft: the person changed their mind about sending it.
    pub fn delete_draft_file(&self, user_id: i64, file_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM draft_files
                 WHERE id = ?1
                   AND draft_id IN (SELECT id FROM drafts WHERE user_id = ?2)",
                params![file_id, user_id],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    fn draft(subject: &str) -> Draft {
        Draft {
            to: "olga@partner.test".into(),
            subject: subject.into(),
            body: "text".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_draft_remembers_what_goes_with_the_email() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "a long password", Role::Admin).unwrap();

        let mut letter = draft("Forward");
        letter.extras = Extras {
            from_alias: "sales@fornax.test".into(),
            carry_files: 42,
            receipt: true,
            ..Default::default()
        };
        let id = store.save_draft(user, &letter).unwrap();

        let back = store.get_draft(user, id).unwrap().unwrap();
        assert_eq!(back.extras, letter.extras);

        // Editing the text does not erase the rest, and vice versa.
        let mut edited = back.clone();
        edited.body = "other text".into();
        edited.extras.receipt = false;
        store.save_draft(user, &edited).unwrap();
        let back = store.get_draft(user, id).unwrap().unwrap();
        assert_eq!(back.extras.carry_files, 42);
        assert!(!back.extras.receipt);
        assert_eq!(store.list_drafts(user).unwrap()[0].extras.from_alias, "sales@fornax.test");
    }

    /// A mailbox and a queued email that grew from a draft.
    fn queued(store: &Store, user: i64, draft_id: i64) -> (i64, i64) {
        use crate::store::models::Security;
        let account = store
            .create_account(
                &crate::crypto::MasterKey::for_tests(),
                &crate::store::users::NewAccount {
                    user_id: user,
                    label: "a".into(),
                    email: "a@example.test".into(),
                    color: String::new(),
                    imap_host: "mail.example.test".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: "a".into(),
                    imap_password: "p".into(),
                    smtp_host: "mail.example.test".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: "a".into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap();
        let outbox = store
            .enqueue_mail(&crate::store::outbox::NewQueued {
                user_id: user,
                account_id: account,
                subject: "subject".into(),
                recipients: vec!["olga@partner.test".into()],
                raw: b"raw".to_vec(),
                message_id: "id@example.test".into(),
                send_at: 0,
            })
            .unwrap();
        store.hold_draft(user, outbox, draft_id).unwrap();
        (account, outbox)
    }

    #[test]
    fn the_draft_of_a_queued_email_waits_invisible_and_returns_on_undo() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "a long password", Role::Admin).unwrap();
        let id = store.save_draft(user, &draft("In the queue")).unwrap();
        store.add_draft_file(user, id, "estimate.pdf", "application/pdf", b"%PDF").unwrap();
        let (_, outbox) = queued(&store, user, id);

        assert!(store.list_drafts(user).unwrap().is_empty(), "a queued email is not a draft");
        assert_eq!(store.count_drafts(user).unwrap(), 0);
        assert!(store.get_draft(user, id).unwrap().is_some(), "but the draft itself is intact");

        // Undo: the queue record disappeared: the draft is visible again, with its file.
        let back = store.cancel_mail(user, outbox).unwrap().unwrap();
        assert_eq!(back.draft_id, Some(id));
        assert_eq!(store.list_drafts(user).unwrap().len(), 1);
        assert_eq!(store.draft_files(user, id).unwrap().len(), 1);
    }

    #[test]
    fn a_sent_email_takes_its_draft_along() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "a long password", Role::Admin).unwrap();
        let id = store.save_draft(user, &draft("Leaving")).unwrap();
        store.add_draft_file(user, id, "estimate.pdf", "application/pdf", b"%PDF").unwrap();
        let (_, outbox) = queued(&store, user, id);

        store.mark_sent(outbox).unwrap();

        assert!(store.get_draft(user, id).unwrap().is_none());
        assert!(store.list_drafts(user).unwrap().is_empty());
        assert!(store.draft_files(user, id).unwrap().is_empty());
    }

    #[test]
    fn someone_elses_draft_cannot_be_tied_to_ones_own_email() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "a long password", Role::Admin).unwrap();
        let guest = store.create_user("guest", "a long password", Role::User).unwrap();
        let theirs = store.save_draft(guest, &draft("Theirs")).unwrap();
        let mine = store.save_draft(derek, &draft("Mine")).unwrap();
        let (_, outbox) = queued(&store, derek, mine);

        store.hold_draft(derek, outbox, theirs).unwrap();
        store.mark_sent(outbox).unwrap();

        assert!(store.get_draft(guest, theirs).unwrap().is_some(), "the other person's draft survived");
    }

    #[test]
    fn the_server_copy_is_scheduled_for_removal_only_if_it_is_there() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "a long password", Role::Admin).unwrap();
        let (account, _) = queued(&store, user, 0);

        // It never went to the server: nothing to remove.
        let local = store.save_draft(user, &draft("Local")).unwrap();
        store.delete_draft(user, local).unwrap();
        assert!(store.draft_graves(10).unwrap().is_empty());

        // It went: both after deletion and after the email was queued.
        let mut letter = draft("On the server");
        letter.account_id = Some(account);
        let synced = store.save_draft(user, &letter).unwrap();
        store.mark_draft_synced(synced).unwrap();
        assert_eq!(store.draft_home(synced).unwrap(), Some(account));

        store.bury_draft_copy(user, synced).unwrap();
        assert_eq!(store.draft_graves(10).unwrap(), [(synced, account)]);
        store.forget_draft_grave(synced, account).unwrap();

        store.delete_draft(user, synced).unwrap();
        assert_eq!(store.draft_graves(10).unwrap(), [(synced, account)]);
        assert_eq!(store.draft_home(synced).unwrap(), None);
    }

    #[test]
    fn an_ordinary_draft_stores_nothing_extra() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "a long password", Role::Admin).unwrap();
        let id = store.save_draft(user, &draft("Simple")).unwrap();

        let raw: String = store
            .with_conn(|conn| Ok(conn.query_row("SELECT extras FROM drafts WHERE id = ?1", [id], |r| r.get(0))?))
            .unwrap();
        assert_eq!(raw, "");
        assert_eq!(Extras::read("not json"), Extras::default());
    }

    #[test]
    fn files_wait_together_with_the_draft_and_leave_with_it() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "a long password", Role::Admin).unwrap();
        let guest = store.create_user("guest", "a long password", Role::User).unwrap();
        let id = store.save_draft(derek, &draft("With files")).unwrap();

        let first = store.add_draft_file(derek, id, "estimate.pdf", "application/pdf", b"%PDF-1").unwrap();
        store.add_draft_file(derek, id, "photo.jpg", "image/jpeg", b"\xff\xd8\xff").unwrap();

        let listed = store.draft_files(derek, id).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!((listed[0].name.as_str(), listed[0].size), ("estimate.pdf", 6));

        // To another person the draft is closed entirely: neither seeing the files, nor
        // slipping in one's own, nor removing someone else's.
        assert!(store.draft_files(guest, id).unwrap().is_empty());
        assert!(store.draft_file_bodies(guest, id).unwrap().is_empty());
        assert!(store.add_draft_file(guest, id, "x", "text/plain", b"x").is_err());
        store.delete_draft_file(guest, first).unwrap();
        assert_eq!(store.draft_files(derek, id).unwrap().len(), 2);

        store.delete_draft_file(derek, first).unwrap();
        let bodies = store.draft_file_bodies(derek, id).unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0].name, "photo.jpg");

        // The draft is deleted: the files go with it, no orphans pile up.
        store.delete_draft(derek, id).unwrap();
        let left: i64 = store
            .with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM draft_files", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn a_text_image_lies_with_the_draft_but_not_among_attachments() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let guest = store.create_user("guest", "long-enough-pass", Role::User).unwrap();
        let id = store.save_draft(derek, &draft("with an image")).unwrap();

        store.add_draft_file(derek, id, "estimate.pdf", "application/pdf", b"%PDF").unwrap();
        let cid = store.add_draft_picture(derek, id, "chart.png", "image/png", b"PNGDATA").unwrap();
        assert_eq!(cid.len(), 32, "the image name is random and long");
        assert!(cid.bytes().all(|b| b.is_ascii_hexdigit()));

        // There is one attachment: the image is not in their list, neither for display
        // nor for sending.
        assert_eq!(store.draft_files(derek, id).unwrap().len(), 1);
        assert_eq!(store.draft_file_bodies(derek, id).unwrap().len(), 1);
        // But the weight is counted together: the email travels with everything at once.
        assert_eq!(store.draft_weight(derek, id).unwrap(), 4 + 7);

        let picture = store.draft_picture(derek, &cid).unwrap().unwrap();
        assert_eq!((picture.mime.as_str(), picture.bytes.as_slice()), ("image/png", b"PNGDATA".as_slice()));
        assert_eq!(store.draft_pictures(derek, id).unwrap().len(), 1);
        assert_eq!(store.draft_pictures_of(id).unwrap()[0].cid, cid);

        // To another person: neither put nor get, even knowing the name.
        assert!(store.add_draft_picture(guest, id, "x.png", "image/png", b"x").is_err());
        assert!(store.draft_picture(guest, &cid).unwrap().is_none());
        assert!(store.draft_pictures(guest, id).unwrap().is_empty());
        assert_eq!(store.draft_weight(guest, id).unwrap(), 0);

        // The draft is gone: so is the image.
        store.delete_draft(derek, id).unwrap();
        assert!(store.draft_picture(derek, &cid).unwrap().is_none());
    }
}
