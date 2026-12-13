// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Mailbox warm-up: state and log.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;

/// Warm-up of one mailbox.
#[derive(Debug, Clone)]
pub struct Warmup {
    pub account_id: i64,
    pub enabled: bool,
    pub daily_target: i64,
    pub started_at: i64,
}

impl Warmup {
    /// How many emails the mailbox should send today.
    ///
    /// The ramp is mandatory: a mailbox that sends twenty emails a day from the start
    /// looks more suspicious than a silent one. Start with two and
    /// add two a day up to the target.
    pub fn today_quota(&self) -> i64 {
        if !self.enabled {
            return 0;
        }
        let days = ((chrono::Utc::now().timestamp() - self.started_at) / 86400).max(0);
        (2 + days * 2).min(self.daily_target)
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Store {
    pub fn warmup_of(&self, account_id: i64) -> Result<Option<Warmup>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT account_id, enabled, daily_target, started_at
                     FROM warmup WHERE account_id = ?1",
                    params![account_id],
                    |row| {
                        Ok(Warmup {
                            account_id: row.get(0)?,
                            enabled: row.get::<_, i64>(1)? != 0,
                            daily_target: row.get(2)?,
                            started_at: row.get(3)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    pub fn set_warmup(&self, account_id: i64, enabled: bool, daily_target: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO warmup (account_id, enabled, daily_target, started_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT (account_id) DO UPDATE SET
                     enabled = ?2,
                     daily_target = ?3,
                     -- The ramp count starts over on every switch-on:
                     -- a mailbox idle for a month ramps up again from two emails.
                     started_at = CASE WHEN warmup.enabled = 0 AND ?2 = 1 THEN ?4
                                       ELSE warmup.started_at END",
                params![account_id, enabled as i64, daily_target.clamp(4, 60), now()],
            )?;
            Ok(())
        })
    }

    /// All mailboxes being warmed up.
    pub fn warming_accounts(&self) -> Result<Vec<Warmup>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT account_id, enabled, daily_target, started_at FROM warmup WHERE enabled = 1",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(Warmup {
                    account_id: row.get(0)?,
                    enabled: true,
                    daily_target: row.get(2)?,
                    started_at: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many warm-up emails the mailbox sent today.
    pub fn warmup_sent_today(&self, account_id: i64) -> Result<i64> {
        let start = crate::when::Local::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .and_then(|dt| dt.and_local_timezone(crate::when::Local).single())
            .map(|dt| dt.timestamp())
            .unwrap_or(0);

        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM warmup_log WHERE from_account = ?1 AND sent_at >= ?2",
                params![account_id, start],
                |row| row.get(0),
            )?)
        })
    }

    pub fn log_warmup(&self, from: i64, to: i64, token: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO warmup_log (from_account, to_account, token, sent_at)
                 VALUES (?1,?2,?3,?4)",
                params![from, to, token, now()],
            )?;
            Ok(())
        })
    }

    /// A warm-up email by its mark: who wrote to whom and whether it was processed.
    ///
    /// It is by this record that the email is recognised as ours. One header is not enough:
    /// anyone can set it, and someone else's email carrying it would silently vanish
    /// from the mailbox.
    pub fn warmup_letter(&self, token: &str) -> Result<Option<WarmLetter>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT from_account, to_account, handled_at IS NOT NULL
                     FROM warmup_log WHERE token = ?1",
                    params![token],
                    |row| {
                        Ok(WarmLetter {
                            from_account: row.get(0)?,
                            to_account: row.get(1)?,
                            handled: row.get(2)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Marks that a warm-up email arrived and was processed. `was_spam` means
    /// it had to be pulled out of spam.
    pub fn mark_warmup_handled(&self, token: &str, was_spam: bool) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE warmup_log SET handled_at = ?1, was_spam = ?2
                 WHERE token = ?3 AND handled_at IS NULL",
                params![now(), was_spam as i64, token],
            )?;
            Ok(())
        })
    }

    /// A warm-up email got a reply.
    pub fn mark_warmup_replied(&self, token: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE warmup_log SET replied = 1 WHERE token = ?1",
                params![token],
            )?;
            Ok(())
        })
    }

    /// Mailboxes between which warm-up emails went recently.
    ///
    /// They must be processed even after warm-up was turned off: emails already
    /// sent will arrive anyway, and they have no business staying in the mailbox.
    pub fn warmup_participants(&self, since: i64) -> Result<Vec<i64>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT to_account FROM warmup_log WHERE sent_at >= ?1
                 UNION
                 SELECT from_account FROM warmup_log WHERE sent_at >= ?1",
            )?;
            let rows = stmt.query_map(params![since], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A warm-up summary over a mailbox's emails: how many were sent, how many arrived and
    /// were processed, how many of them had to be pulled out of spam, how many got
    /// a reply. The spam share is the number all this is for.
    pub fn warmup_stats(&self, account_id: i64, days: i64) -> Result<WarmStats> {
        let border = now() - days * 86400;
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*),
                        coalesce(sum(handled_at IS NOT NULL), 0),
                        coalesce(sum(was_spam), 0),
                        coalesce(sum(replied), 0)
                 FROM warmup_log
                 WHERE from_account = ?1 AND sent_at >= ?2",
                params![account_id, border],
                |row| {
                    Ok(WarmStats {
                        sent: row.get(0)?,
                        handled: row.get(1)?,
                        spam: row.get(2)?,
                        replied: row.get(3)?,
                    })
                },
            )?)
        })
    }
}

/// A warm-up email as written in the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmLetter {
    pub from_account: i64,
    pub to_account: i64,
    pub handled: bool,
}

/// Warm-up results of a mailbox over a period.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WarmStats {
    pub sent: i64,
    pub handled: i64,
    pub spam: i64,
    pub replied: i64,
}

impl WarmStats {
    /// The share of emails that landed in the recipient's spam, as a percentage of
    /// those that arrived: we know nothing about those that did not.
    pub fn spam_rate(&self) -> i64 {
        if self.handled > 0 { self.spam * 100 / self.handled } else { 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_is_kept_for_every_email() {
        let store = Store::open_in_memory().unwrap();
        store.log_warmup(1, 2, "aaa").unwrap();
        store.log_warmup(1, 2, "bbb").unwrap();
        store.log_warmup(1, 3, "ccc").unwrap();

        assert_eq!(
            store.warmup_letter("aaa").unwrap(),
            Some(WarmLetter { from_account: 1, to_account: 2, handled: false })
        );
        assert_eq!(store.warmup_letter("someone-else").unwrap(), None);

        store.mark_warmup_handled("aaa", true).unwrap();
        store.mark_warmup_handled("bbb", false).unwrap();
        store.mark_warmup_replied("bbb").unwrap();

        // Processing the same email again does not rewrite the outcome: an email
        // pulled out of spam stays pulled out of spam.
        store.mark_warmup_handled("aaa", false).unwrap();

        let stats = store.warmup_stats(1, 14).unwrap();
        assert_eq!(stats, WarmStats { sent: 3, handled: 2, spam: 1, replied: 1 });
        assert_eq!(stats.spam_rate(), 50);
        assert!(store.warmup_letter("aaa").unwrap().unwrap().handled);

        let mut who = store.warmup_participants(0).unwrap();
        who.sort_unstable();
        assert_eq!(who, [1, 2, 3]);
    }

    #[test]
    fn no_spam_share_is_made_up_without_arrived_emails() {
        assert_eq!(WarmStats { sent: 5, ..Default::default() }.spam_rate(), 0);
    }
}
