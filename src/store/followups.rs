// SPDX-License-Identifier: AGPL-3.0-only
//! Reminders about emails left without a reply.

use anyhow::Result;
use rusqlite::params;

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone)]
pub struct Followup {
    pub id: i64,
    pub to_addr: String,
    pub subject: String,
    pub sent_at: i64,
    pub due_at: i64,
    /// Due and no reply: these are shown first.
    pub overdue: bool,
}

impl Store {
    pub fn add_followup(
        &self,
        user_id: i64,
        account_id: i64,
        message_ref: &str,
        to_addr: &str,
        subject: &str,
        due_at: i64,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO followups
                     (user_id, account_id, message_ref, to_addr, subject, sent_at, due_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![user_id, account_id, message_ref, to_addr, subject, now(), due_at],
            )?;
            Ok(())
        })
    }

    /// Open follow-ups. Overdue ones first: they are the reason to
    /// open this list.
    pub fn open_followups(&self, user_id: i64) -> Result<Vec<Followup>> {
        let moment = now();
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, to_addr, subject, sent_at, due_at
                 FROM followups
                 WHERE user_id = ?1 AND answered_at IS NULL AND closed_at IS NULL
                 ORDER BY due_at",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                let due_at: i64 = row.get(4)?;
                Ok(Followup {
                    id: row.get(0)?,
                    to_addr: row.get(1)?,
                    subject: row.get(2)?,
                    sent_at: row.get(3)?,
                    due_at,
                    overdue: due_at <= moment,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many follow-ups are overdue: this number goes on the sidebar button.
    ///
    /// Only overdue ones are counted: a number next to a section must mean
    /// "there is work here", not "something is lying here".
    pub fn overdue_count(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM followups
                 WHERE user_id = ?1 AND answered_at IS NULL AND closed_at IS NULL AND due_at <= ?2",
                params![user_id, now()],
                |row| row.get(0),
            )?)
        })
    }

    /// Removes follow-ups for an email that never left: the send was
    /// cancelled. Waiting for a reply to an unsent email means getting a reminder in three days
    /// about an email the recipient never saw.
    pub fn drop_followups(&self, user_id: i64, message_ref: &str) -> Result<()> {
        if message_ref.trim().is_empty() {
            return Ok(());
        }
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM followups WHERE user_id = ?1 AND message_ref = ?2",
                params![user_id, message_ref],
            )?;
            Ok(())
        })
    }

    pub fn close_followup(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE followups SET closed_at = ?1 WHERE id = ?2 AND user_id = ?3",
                params![now(), id, user_id],
            )?;
            Ok(())
        })
    }

    /// Clears follow-ups that got a reply.
    ///
    /// A reply is recognised two ways. Exactly: the email refers to our
    /// Message-ID in `In-Reply-To` or `References`. Approximately: the
    /// same address wrote after our email: people very often reply
    /// with a new email rather than the reply button, and without this case half
    /// of the reminders would hang forever.
    pub fn catch_answers(&self, since: i64) -> Result<usize> {
        self.with_conn(|conn| {
            let closed = conn.execute(
                "UPDATE followups SET answered_at = ?1
                 WHERE answered_at IS NULL AND closed_at IS NULL
                   AND EXISTS (
                     SELECT 1 FROM messages m
                     JOIN folders f ON f.id = m.folder_id AND f.role = 'inbox'
                     WHERE m.indexed_at > ?2
                       AND (
                         m.in_reply_to = followups.message_ref
                         OR instr(coalesce(m.refs, ''), followups.message_ref) > 0
                         OR (lower_u(m.from_addr) = lower_u(followups.to_addr)
                             AND m.received_at >= followups.sent_at)
                       )
                   )",
                params![now(), since],
            )?;
            Ok(closed)
        })
    }
}
