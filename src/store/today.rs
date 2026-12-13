// SPDX-License-Identifier: AGPL-3.0-only
//! Data for the "Today" screen.
//!
//! The screen answers one question (what to work on), and every block on it
//! must be an answer, not a decoration. So there is no "activity this
//! month" or "total emails" here: such numbers are pleasant to look at and impossible
//! to use.
//!
//! Everything is counted by index queries. Opening emails from disk for the home
//! page is not allowed: it opens more often than all the others.

use anyhow::Result;
use rusqlite::params;

use super::Store;
use super::models::{Flags, MessageSummary};

/// A "waiting for a reply" row: our email that got no answer.
#[derive(Debug, Clone)]
pub struct Waiting {
    pub id: i64,
    pub subject: String,
    /// Whom we wrote to.
    pub to: String,
    pub sent_at: i64,
    /// How many days have passed.
    pub days: i64,
}

/// A meeting from an invitation.
#[derive(Debug, Clone)]
pub struct Meeting {
    pub id: i64,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub starts_at: i64,
}

/// How many emails arrived on each of the last days.
#[derive(Debug, Clone)]
pub struct DayLoad {
    /// The start of the day.
    pub day: i64,
    pub count: i64,
    /// How many of them were never read.
    pub unread: i64,
}

/// A mailbox's state: what is worth knowing before you discover missing mail.
#[derive(Debug, Clone)]
pub struct BoxHealth {
    pub id: i64,
    pub label: String,
    pub email: String,
    pub unread: i64,
    pub last_sync_at: Option<i64>,
    pub error: Option<String>,
}

/// The "our email met with silence" condition: one for the list and the number.
///
/// Parameters: ?1 is the person, ?2 is "not newer" (sent before this
/// time), ?3 is "not older".
const SILENT: &str = "
    JOIN folders f ON f.id = m.folder_id AND f.role = 'sent'
    JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
    WHERE m.received_at <= ?2
      AND m.received_at >= ?3
      AND m.has_calendar = 0
      -- Read receipts are written by the client itself, in both languages.
      AND m.subject NOT LIKE 'Прочитано: %'
      AND m.subject NOT LIKE 'Read: %'
      -- No answer: nothing new appeared in the thread after us.
      AND NOT EXISTS (
          SELECT 1 FROM messages r
          WHERE r.thread_id = m.thread_id
            AND r.received_at > m.received_at
            AND r.folder_id != m.folder_id
      )
      -- Not to oneself.
      AND NOT EXISTS (
          SELECT 1 FROM accounts own
          JOIN account_access oa ON oa.account_id = own.id AND oa.user_id = ?1
          WHERE instr(lower(m.to_addrs), '\"' || lower(own.email) || '\"') > 0
      )
      -- Not to an outreach donor.
      AND NOT EXISTS (
          SELECT 1 FROM prospects p
          JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = ?1
          WHERE p.email <> ''
            AND instr(lower(m.to_addrs), '\"' || lower(p.email) || '\"') > 0
      )
      -- The email has no wait yet: neither explicit nor removed by hand.
      AND NOT EXISTS (
          SELECT 1 FROM followups fu
          WHERE fu.user_id = ?1 AND fu.message_ref = m.message_id
      )";

impl Store {
    /// Emails waiting for a reply from us.
    ///
    /// The sign is simple and honest: an email in the inbox, unread or
    /// flagged, and we have not replied to it yet: the conversation has no email of ours
    /// that is newer. We do not undertake to guess "is it important" from the words: that is
    /// exactly what people dislike smart folders for.
    pub fn needs_reply(&self, user_id: i64, limit: i64) -> Result<Vec<MessageSummary>> {
        let sql = format!(
            "SELECT {cols}
             FROM messages m
             JOIN folders f ON f.id = m.folder_id AND f.role = 'inbox'
             JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
             WHERE m.snoozed_until IS NULL
               AND ((m.flags & ?2) = 0 OR (m.flags & ?3) != 0)
               -- A reply counts as given if the same thread has an email
               -- from Sent newer than the incoming one.
               AND NOT EXISTS (
                   SELECT 1 FROM messages r
                   JOIN folders rf ON rf.id = r.folder_id AND rf.role = 'sent'
                   WHERE r.thread_id = m.thread_id AND r.received_at > m.received_at
               )
             ORDER BY coalesce(m.woke_at, m.received_at) DESC
             LIMIT ?4",
            cols = super::messages::summary_columns()
        );

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params![user_id, Flags::SEEN, Flags::FLAGGED, limit],
                super::messages::row_to_summary,
            )?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Our emails met with silence.
    ///
    /// This is the second half of the same thought: mail is not only an incoming stream.
    /// An email sent a week ago and left without a reply is not visible
    /// anywhere, and it is remembered by chance.
    ///
    /// So that the list does not turn into noise, it does not include what
    /// no reply is expected for:
    ///   * emails older than `max_days`: nobody will chase two-month-old
    ///     silence on a hint;
    ///   * meeting invitations and read receipts: they are written
    ///     by the client itself;
    ///   * emails to oneself (including correspondence between one's own mailboxes
    ///     during warm-up);
    ///   * emails to outreach donors: outreach watches them itself;
    ///   * emails that already have a wait, explicit or removed by hand.
    pub fn waiting_answer(
        &self,
        user_id: i64,
        min_days: i64,
        max_days: i64,
        limit: i64,
    ) -> Result<Vec<Waiting>> {
        let now = chrono::Utc::now().timestamp();
        let sql = format!(
            "SELECT m.id, m.subject, m.to_addrs, m.received_at
             FROM messages m
             {SILENT}
             ORDER BY m.received_at DESC
             LIMIT ?4"
        );

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params![user_id, now - min_days * 86400, now - max_days * 86400, limit],
                |row| {
                    let sent_at: i64 = row.get(3)?;
                    let to: String = row.get(2)?;
                    Ok(Waiting {
                        id: row.get(0)?,
                        subject: row.get(1)?,
                        // The addresses lie as a JSON array; for a list row
                        // the first is enough: the rest will not fit.
                        to: serde_json::from_str::<Vec<String>>(&to)
                            .ok()
                            .and_then(|list| list.first().cloned())
                            .unwrap_or_default(),
                        sent_at,
                        days: (now - sent_at) / 86400,
                    })
                },
            )?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many emails in total are met with silence: the number for the
    /// "Today" screen. It is counted with the same condition as the list itself: a number
    /// that disagrees with the list under it is worse than none.
    pub fn waiting_answer_count(&self, user_id: i64, min_days: i64, max_days: i64) -> Result<i64> {
        let now = chrono::Utc::now().timestamp();
        let sql = format!("SELECT count(*) FROM messages m {SILENT}");

        self.with_conn(|conn| {
            Ok(conn.query_row(
                &sql,
                params![user_id, now - min_days * 86400, now - max_days * 86400],
                |row| row.get(0),
            )?)
        })
    }

    /// Removes an email from "silence in reply" by hand: agreed otherwise,
    /// the question went away, no reply was expected.
    ///
    /// It is remembered as a wait removed in the same second: by it the email
    /// no longer counts as "silence".
    pub fn dismiss_waiting(&self, user_id: i64, message_id: i64) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO followups
                     (user_id, account_id, message_ref, to_addr, subject, sent_at, due_at, closed_at)
                 SELECT ?1, m.account_id, m.message_id, '', m.subject, m.received_at, ?2, ?2
                 FROM messages m
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 WHERE m.id = ?3 AND m.message_id IS NOT NULL",
                params![user_id, now, message_id],
            )?;
            Ok(())
        })
    }

    /// The nearest meetings from invitations.
    pub fn upcoming_meetings(&self, user_id: i64, limit: i64) -> Result<Vec<Meeting>> {
        // The start of the current hour: a meeting going on right now must not
        // drop out of the "nearest".
        let from = chrono::Utc::now().timestamp() - 3600;

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.subject, m.from_name, m.from_addr, m.event_at
                 FROM messages m
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 WHERE m.event_at IS NOT NULL AND m.event_at >= ?2
                 ORDER BY m.event_at
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![user_id, from, limit], |row| {
                Ok(Meeting {
                    id: row.get(0)?,
                    subject: row.get(1)?,
                    from_name: row.get(2)?,
                    from_addr: row.get(3)?,
                    starts_at: row.get(4)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The flow of emails by day: as many days as are asked for, that many we return.
    ///
    /// This is the only number on the screen that looks back. It answers
    /// "is today a lot or as usual": without yesterday next to it, today's
    /// hundred emails mean nothing.
    pub fn week_load(&self, user_id: i64, days: i64) -> Result<Vec<DayLoad>> {
        let mut out = Vec::with_capacity(days as usize);

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT count(*), sum(CASE WHEN (m.flags & ?4) = 0 THEN 1 ELSE 0 END)
                 FROM messages m
                 JOIN folders f ON f.id = m.folder_id AND f.role = 'inbox'
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 WHERE m.received_at >= ?2 AND m.received_at < ?3",
            )?;

            // Day boundaries are counted in local time: "yesterday" is yesterday for
            // the person, not by Greenwich.
            let today = crate::when::Local::now()
                .date_naive()
                .and_hms_opt(0, 0, 0)
                .map(|dt| dt.and_local_timezone(crate::when::Local).unwrap().timestamp())
                .unwrap_or(0);

            for back in (0..days).rev() {
                let start = today - back * 86400;
                let end = start + 86400;
                let (count, unread): (i64, Option<i64>) =
                    stmt.query_row(params![user_id, start, end, Flags::SEEN], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;
                out.push(DayLoad {
                    day: start,
                    count,
                    unread: unread.unwrap_or(0),
                });
            }
            Ok(())
        })?;

        Ok(out)
    }

    /// The state of the connected mailboxes.
    pub fn boxes_health(&self, user_id: i64) -> Result<Vec<BoxHealth>> {
        // The mailbox summary is about all mail: it is a report, not a to-do counter.
        let unread = self.unread_by_account(user_id, false)?;

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.id, a.label, a.email, a.last_sync_at, a.last_error
                 FROM accounts a
                 JOIN account_access acc ON acc.account_id = a.id AND acc.user_id = ?1
                 ORDER BY a.sort_order, a.id",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                let id: i64 = row.get(0)?;
                Ok(BoxHealth {
                    id,
                    label: row.get(1)?,
                    email: row.get(2)?,
                    unread: unread
                        .iter()
                        .find(|(acc, _)| *acc == id)
                        .map(|(_, c)| *c)
                        .unwrap_or(0),
                    last_sync_at: row.get(3)?,
                    error: row.get(4)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Emails with attachments whose invitation is not parsed yet.
    ///
    /// The meeting sign is set at indexing, but emails downloaded by earlier
    /// versions did not get it, and that is all the mail already stored. We parse them
    /// once at startup: without this, "Meetings" stay empty for a person who
    /// gets invitations every day.
    pub fn calendar_candidates(&self, limit: i64) -> Result<Vec<(i64, String)>> {
        // Only fresh ones: a year-old invitation will not get into
        // "nearest" anyway, while the email body would have to be read from disk.
        let border = chrono::Utc::now().timestamp() - 90 * 86400;

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, body_path FROM messages
                 WHERE has_attachments = 1
                   AND has_calendar = 0
                   AND body_path IS NOT NULL
                   AND received_at >= ?1
                 ORDER BY received_at DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![border, limit], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Remembers a parsed invitation.
    pub fn set_calendar(&self, id: i64, starts_at: Option<i64>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE messages SET has_calendar = 1, event_at = ?1 WHERE id = ?2",
                params![starts_at, id],
            )?;
            Ok(())
        })
    }

    /// How many emails arrived today and how many of them are not dealt with yet.
    pub fn today_counts(&self, user_id: i64) -> Result<(i64, i64)> {
        let today = crate::when::Local::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .map(|dt| dt.and_local_timezone(crate::when::Local).unwrap().timestamp())
            .unwrap_or(0);

        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*), sum(CASE WHEN (m.flags & ?3) = 0 THEN 1 ELSE 0 END)
                 FROM messages m
                 JOIN folders f ON f.id = m.folder_id AND f.role = 'inbox'
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 WHERE m.received_at >= ?2",
                params![user_id, today, Flags::SEEN],
                |row| Ok((row.get(0)?, row.get::<_, Option<i64>>(1)?.unwrap_or(0))),
            )?)
        })
    }
}
