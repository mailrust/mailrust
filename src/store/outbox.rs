// SPDX-License-Identifier: AGPL-3.0-only
//! The send queue.
//!
//! An email does not leave straight from the form. It lands here as ready bytes, and
//! a few seconds later the background sender picks it up. The pause is exactly
//! "undo send": while the email is in the queue, it belongs to nobody yet. The same
//! mechanism gives "send later": only the time differs.
//!
//! The finished email is stored whole, not the form fields. Rebuilding the email
//! right before sending means risking that something other than what
//! the person saw on screen goes out.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;

/// An email in the queue.
#[derive(Debug, Clone)]
pub struct Queued {
    pub id: i64,
    pub account_id: i64,
    pub subject: String,
    pub recipients: Vec<String>,
    pub raw: Vec<u8>,
    pub send_at: i64,
    pub status: String,
    pub last_error: Option<String>,
    /// The draft the email grew from. It waits until the email leaves:
    /// undoing the send brings exactly that draft back to the editor.
    pub draft_id: Option<i64>,
    /// The email's `Message-ID`: waiting for a reply is tied to the email by it.
    pub message_id: String,
    /// What kind of email this is: empty means an ordinary one from the editor; `reaction`
    /// is an icon reply; `auto` is one sent by a rule. The last two had
    /// no editor, and undoing them simply takes them off sending.
    /// `campaign` is an outreach campaign email: the campaign learns its fate.
    /// `service` is a service email (subscription confirmation): it leaves without a copy in
    /// "Sent" and, once gone, disappears from the queue. `api` is a site email
    /// sent with a key: the same, and its fate is kept by its own record.
    pub kind: String,
}

/// The queue columns in the order `row_to_queued` reads them.
/// Kinds of email that are not written by a person: subscription confirmations and site
/// emails. They are not in "Outbox", and they cannot be cancelled or hurried by hand.
const MACHINE: &str = "'service', 'api'";

const QUEUED: &str =
    "id, account_id, subject, recipients, raw, send_at, status, last_error, draft_id, message_id, kind";

/// A new email for the queue.
#[derive(Debug, Clone)]
pub struct NewQueued {
    pub user_id: i64,
    pub account_id: i64,
    pub subject: String,
    pub recipients: Vec<String>,
    pub raw: Vec<u8>,
    pub message_id: String,
    pub send_at: i64,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Store {
    pub fn enqueue_mail(&self, mail: &NewQueued) -> Result<i64> {
        let recipients = serde_json::to_string(&mail.recipients)?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO outbox (user_id, account_id, subject, recipients, raw,
                                     message_id, send_at, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    mail.user_id,
                    mail.account_id,
                    mail.subject,
                    recipients,
                    mail.raw,
                    mail.message_id,
                    mail.send_at,
                    now(),
                ],
            )
            .context("cannot queue the email")?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Marks the kind of a queued email: `reaction` is an icon reply, `auto` is
    /// one sent by a rule. An ordinary email needs no mark.
    pub fn set_mail_kind(&self, id: i64, kind: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE outbox SET kind = ?1 WHERE id = ?2", params![kind, id])?;
            Ok(())
        })
    }

    /// Emails whose time to leave has come.
    ///
    /// The status changes right here, in one go with the selection: otherwise two passes
    /// in a row would take one email twice and the recipient would see a duplicate.
    pub fn take_due_mail(&self, limit: i64) -> Result<Vec<Queued>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {QUEUED}
                 FROM outbox
                 WHERE status = 'waiting' AND send_at <= ?1
                 ORDER BY send_at
                 LIMIT ?2"
            ))?;
            let rows: Vec<Queued> = stmt
                .query_map(params![now(), limit], row_to_queued)?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            for mail in &rows {
                conn.execute(
                    "UPDATE outbox SET status = 'sending', attempts = attempts + 1 WHERE id = ?1",
                    params![mail.id],
                )?;
            }

            Ok(rows)
        })
    }

    /// The email has gone. The record is kept: it shows what was sent and when.
    /// Ties its draft to a queued email: only one's own.
    pub fn hold_draft(&self, user_id: i64, outbox_id: i64, draft_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE outbox SET draft_id = ?3
                 WHERE id = ?1 AND user_id = ?2
                   AND EXISTS (SELECT 1 FROM drafts WHERE id = ?3 AND user_id = ?2)",
                params![outbox_id, user_id, draft_id],
            )?;
            Ok(())
        })
    }

    /// The email has gone. Its draft is no longer needed and goes in the same
    /// transaction: otherwise a failure between the two steps would make the sent email
    /// pop up in drafts, and it would be sent a second time.
    pub fn mark_sent(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM drafts WHERE id = (SELECT draft_id FROM outbox WHERE id = ?1)",
                params![id],
            )?;
            tx.execute(
                "UPDATE outbox SET status = 'sent', last_error = NULL, draft_id = NULL WHERE id = ?1",
                params![id],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Removes from the queue an email whose fate is settled: a service one or
    /// a site email. There are thousands of them, and the queue has no reason to remember each.
    pub fn forget_sent_mail(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM outbox WHERE id = ?1 AND status IN ('sent', 'failed')", params![id])?;
            Ok(())
        })
    }

    /// Sending failed.
    ///
    /// The first attempts go back to the queue with a delay: mail servers
    /// go down and come back up, and an email must not be lost because of a minute-long
    /// failure. After several failures we give up and show it to the person:
    /// silently retrying forever is worse than telling the truth.
    ///
    /// Returns `true` when we gave up: the email will not leave by itself any more.
    /// Puts an email back to wait until a moment, without spending an attempt: it did not
    /// fail, its mailbox used up its emails for the day (hosting mode).
    pub fn defer_mail(&self, id: i64, until: i64, error: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE outbox SET status = 'waiting', send_at = ?1, last_error = ?2, attempts = max(attempts - 1, 0) WHERE id = ?3",
                params![until, error, id],
            )?;
            Ok(())
        })
    }

    pub fn mark_failed(&self, id: i64, error: &str, retry_in: i64, max_attempts: i64) -> Result<bool> {
        self.with_conn(|conn| {
            let attempts: i64 = conn.query_row(
                "SELECT attempts FROM outbox WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )?;

            if attempts < max_attempts {
                conn.execute(
                    "UPDATE outbox SET status = 'waiting', send_at = ?1, last_error = ?2
                     WHERE id = ?3",
                    params![now() + retry_in, error, id],
                )?;
                Ok(false)
            } else {
                conn.execute(
                    "UPDATE outbox SET status = 'failed', last_error = ?1 WHERE id = ?2",
                    params![error, id],
                )?;
                Ok(true)
            }
        })
    }

    /// One person's queue: what is shown in "Outbox".
    ///
    /// Emails not written by a person are not here: subscription confirmations
    /// and site emails go by the hundreds, and one's own three emails would be
    /// impossible to find among them. They have their own records: the subscriber list and the key log.
    pub fn list_outbox(&self, user_id: i64) -> Result<Vec<Queued>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {QUEUED}
                 FROM outbox
                 WHERE user_id = ?1 AND status != 'sent' AND kind NOT IN ({MACHINE})
                 ORDER BY send_at"
            ))?;
            let rows = stmt.query_map(params![user_id], row_to_queued)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A person's whole queue, together with the emails not written by them.
    /// The screen does not need it, the checks do: to see that a subscription
    /// confirmation got into the queue.
    #[cfg(test)]
    pub fn list_queue(&self, user_id: i64) -> Result<Vec<Queued>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {QUEUED}
                 FROM outbox
                 WHERE user_id = ?1 AND status != 'sent'
                 ORDER BY send_at, id"
            ))?;
            let rows = stmt.query_map(params![user_id], row_to_queued)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many emails are waiting to be sent, for the counter in the navigation.
    pub fn count_outbox(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                &format!("SELECT count(*) FROM outbox WHERE user_id = ?1 AND status != 'sent' AND kind NOT IN ({MACHINE})"),
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }

    /// How many seconds an email has left to wait in the queue, for the countdown next
    /// to "undo". `None` means the email is no longer in the queue or belongs to someone else.
    ///
    /// The countdown must run from the real deadline, not from "ten seconds from
    /// the moment the page opened": the page could take three
    /// seconds to load, and the button would promise time that is already gone.
    pub fn mail_wait(&self, user_id: i64, id: i64) -> Result<Option<i64>> {
        self.with_conn(|conn| {
            let send_at: Option<i64> = conn
                .query_row(
                    "SELECT send_at FROM outbox WHERE id = ?1 AND user_id = ?2 AND status = 'waiting'",
                    params![id, user_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(send_at.map(|at| (at - now()).max(0)))
        })
    }

    /// Takes an email out of the queue: "undo send".
    ///
    /// Returns it whole: a cancelled email is not thrown away but
    /// opens back in the editor. The status condition does not let cancelling
    /// what is already leaving: the race here is settled by the database, not by the order of clicks.
    pub fn cancel_mail(&self, user_id: i64, id: i64) -> Result<Option<Queued>> {
        self.with_conn(|conn| {
            let mail = conn
                .query_row(
                    &format!(
                        "SELECT {QUEUED}
                         FROM outbox
                         WHERE id = ?1 AND user_id = ?2 AND status IN ('waiting', 'failed') AND kind NOT IN ({MACHINE})"
                    ),
                    params![id, user_id],
                    row_to_queued,
                )
                .optional()?;

            if mail.is_some() {
                conn.execute(
                    "DELETE FROM outbox WHERE id = ?1 AND user_id = ?2 AND status IN ('waiting','failed')",
                    params![id, user_id],
                )?;
            }
            Ok(mail)
        })
    }

    /// Send right now, for an email waiting for its hour.
    pub fn send_now(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                &format!(
                    "UPDATE outbox SET send_at = ?1, status = 'waiting'
                     WHERE id = ?2 AND user_id = ?3 AND status IN ('waiting', 'failed') AND kind NOT IN ({MACHINE})"
                ),
                params![now(), id, user_id],
            )?;
            Ok(())
        })
    }
}

fn row_to_queued(row: &rusqlite::Row<'_>) -> rusqlite::Result<Queued> {
    Ok(Queued {
        id: row.get(0)?,
        account_id: row.get(1)?,
        subject: row.get(2)?,
        recipients: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default(),
        raw: row.get(4)?,
        send_at: row.get(5)?,
        status: row.get(6)?,
        last_error: row.get(7)?,
        draft_id: row.get(8)?,
        message_id: row.get(9)?,
        kind: row.get(10)?,
    })
}
