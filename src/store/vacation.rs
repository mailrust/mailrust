// SPDX-License-Identifier: AGPL-3.0-only
//! The auto-responder and address aliases.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;

/// An out-of-office reply.
#[derive(Debug, Clone, Default)]
pub struct Vacation {
    pub enabled: bool,
    pub subject: String,
    pub body: String,
    pub starts_at: Option<i64>,
    pub ends_at: Option<i64>,
}

impl Vacation {
    /// Whether the auto-reply is active right now.
    ///
    /// Both the switch and the dates are checked: people almost always forget to turn
    /// the auto-responder off, so the end date is not decoration but insurance.
    pub fn active_now(&self) -> bool {
        if !self.enabled {
            return false;
        }
        let now = chrono::Utc::now().timestamp();
        self.starts_at.map(|t| now >= t).unwrap_or(true)
            && self.ends_at.map(|t| now <= t).unwrap_or(true)
    }

    /// Whether an email that arrived at that time deserves the auto-reply.
    ///
    /// We answer mail that arrives now, not the archive. Migrating
    /// from an old server and importing mbox put years-old emails into the mailbox,
    /// and to mail processing they look new: without this cut-off
    /// an active auto-responder would write "I am on holiday" to everyone who wrote
    /// to the person in recent years.
    pub fn answers(&self, received_at: i64, now: i64) -> bool {
        received_at >= now - super::models::FRESH_MAIL_SECS
            && self.starts_at.is_none_or(|from| received_at >= from)
    }
}

#[cfg(test)]
mod answer_tests {
    use super::Vacation;

    #[test]
    fn auto_reply_is_for_fresh_mail_not_the_archive() {
        let now = 1_791_270_000;
        let day = 86_400;
        let open = Vacation { enabled: true, subject: String::new(), body: String::new(), starts_at: None, ends_at: None };

        assert!(open.answers(now - 60, now), "an email from a minute ago");
        assert!(open.answers(now - 2 * day, now), "an email that waited over the weekend");
        assert!(!open.answers(now - 40 * day, now), "an email from a migrated archive");

        // The holiday started yesterday: the email from the day before came before it.
        let started = Vacation { starts_at: Some(now - day), ..open };
        assert!(started.answers(now - 3600, now));
        assert!(!started.answers(now - 2 * day, now));
    }
}

/// An address this mailbox may write from.
#[derive(Debug, Clone)]
pub struct Alias {
    pub id: i64,
    pub account_id: i64,
    pub email: String,
    pub name: String,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Store {
    pub fn vacation_of(&self, account_id: i64) -> Result<Vacation> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT enabled, subject, body, starts_at, ends_at
                     FROM vacation WHERE account_id = ?1",
                    params![account_id],
                    |row| {
                        Ok(Vacation {
                            enabled: row.get::<_, i64>(0)? != 0,
                            subject: row.get(1)?,
                            body: row.get(2)?,
                            starts_at: row.get(3)?,
                            ends_at: row.get(4)?,
                        })
                    },
                )
                .optional()?
                .unwrap_or_default())
        })
    }

    pub fn set_vacation(&self, account_id: i64, v: &Vacation) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO vacation (account_id, enabled, subject, body, starts_at, ends_at, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT (account_id) DO UPDATE SET
                     enabled = ?2, subject = ?3, body = ?4, starts_at = ?5, ends_at = ?6",
                params![
                    account_id,
                    v.enabled as i64,
                    v.subject,
                    v.body,
                    v.starts_at,
                    v.ends_at,
                    now()
                ],
            )?;
            Ok(())
        })
    }

    /// Whether this address was already answered in the last day.
    ///
    /// A day, because the conversation is alive: a person may write several
    /// times a day and does not need as many identical auto-replies.
    pub fn vacation_answered(&self, account_id: i64, addr: &str) -> Result<bool> {
        let border = now() - 24 * 3600;
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT sent_at FROM vacation_sent WHERE account_id = ?1 AND addr = ?2",
                    params![account_id, addr.to_lowercase()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .map(|at| at > border)
                .unwrap_or(false))
        })
    }

    pub fn mark_vacation_answered(&self, account_id: i64, addr: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO vacation_sent (account_id, addr, sent_at) VALUES (?1,?2,?3)
                 ON CONFLICT (account_id, addr) DO UPDATE SET sent_at = ?3",
                params![account_id, addr.to_lowercase(), now()],
            )?;
            Ok(())
        })
    }

    pub fn list_aliases(&self, user_id: i64) -> Result<Vec<Alias>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.id, a.account_id, a.email, a.name
                 FROM aliases a
                 JOIN account_access acc ON acc.account_id = a.account_id AND acc.user_id = ?1
                 ORDER BY a.account_id, a.email",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok(Alias {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    email: row.get(2)?,
                    name: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn add_alias(&self, account_id: i64, email: &str, name: &str) -> Result<()> {
        let email = email.trim().to_lowercase();
        anyhow::ensure!(email.contains('@'), crate::i18n::told("told_address"));

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO aliases (account_id, email, name, created_at) VALUES (?1,?2,?3,?4)
                 ON CONFLICT (account_id, email) DO UPDATE SET name = ?3",
                params![account_id, email, name.trim(), now()],
            )?;
            Ok(())
        })
    }

    pub fn delete_alias(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM aliases WHERE id = ?1 AND account_id IN (
                     SELECT account_id FROM account_access WHERE user_id = ?2
                 )",
                params![id, user_id],
            )?;
            Ok(())
        })
    }

    /// The alias for an address: sending needs it to fill in the name and signature.
    pub fn alias_by_email(&self, account_id: i64, email: &str) -> Result<Option<Alias>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, account_id, email, name
                     FROM aliases WHERE account_id = ?1 AND email = ?2",
                    params![account_id, email.trim().to_lowercase()],
                    |row| {
                        Ok(Alias {
                            id: row.get(0)?,
                            account_id: row.get(1)?,
                            email: row.get(2)?,
                            name: row.get(3)?,
                        })
                    },
                )
                .optional()?)
        })
    }
}
