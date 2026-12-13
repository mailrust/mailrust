// SPDX-License-Identifier: AGPL-3.0-only
//! Threads a person chose to mute.
//!
//! There are conversations you are on but have no intention of joining:
//! twenty people choosing a date for the office party. Every new email in it
//! lands in the inbox again. "Mute", as in Gmail, removes
//! the thread from the inbox and keeps its new emails out: they go
//! straight to the archive. It can be found with the `is:muted` search and restored there.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;

impl Store {
    /// Records that the thread is muted. `true` means it was not before.
    pub fn mute_thread(&self, user_id: i64, thread_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            let added = conn.execute(
                "INSERT INTO muted_threads (user_id, thread_id, created_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT DO NOTHING",
                params![user_id, thread_id, chrono::Utc::now().timestamp()],
            )?;
            Ok(added > 0)
        })
    }

    /// Unmutes. `true` means it was muted.
    pub fn unmute_thread(&self, user_id: i64, thread_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            let gone = conn.execute(
                "DELETE FROM muted_threads WHERE user_id = ?1 AND thread_id = ?2",
                params![user_id, thread_id],
            )?;
            Ok(gone > 0)
        })
    }

    pub fn is_muted(&self, user_id: i64, thread_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM muted_threads WHERE user_id = ?1 AND thread_id = ?2",
                    params![user_id, thread_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(found.is_some())
        })
    }

    /// Emails of these threads that are in the inbox now: what
    /// muting carries off to the archive.
    pub fn thread_inbox_ids(&self, user_id: i64, threads: &[i64]) -> Result<Vec<i64>> {
        if threads.is_empty() {
            return Ok(Vec::new());
        }
        let places = threads.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT m.id FROM messages m
             JOIN folders f ON f.id = m.folder_id AND f.role = 'inbox'
             JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?
             WHERE coalesce(m.thread_id, m.id) IN ({places}) AND m.reaction = 0"
        );
        self.with_conn(|conn| {
            let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(user_id)];
            for thread in threads {
                values.push(Box::new(*thread));
            }
            let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(|v| v.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(refs.as_slice(), |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Whether this thread is muted by anyone allowed to manage
    /// the mailbox's emails. Someone with read-only access does not move emails to
    /// the archive, neither directly nor with their "mute".
    pub fn muted_for_account(&self, account_id: i64, thread_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM muted_threads mt
                     JOIN account_access acc ON acc.user_id = mt.user_id AND acc.account_id = ?1
                     WHERE mt.thread_id = ?2 AND acc.level != 'read' LIMIT 1",
                    params![account_id, thread_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(found.is_some())
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::store::Store;

    #[test]
    fn muting_is_recorded_and_lifted() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", crate::store::models::Role::Admin).unwrap();

        assert!(!store.is_muted(user, 7).unwrap());
        assert!(store.mute_thread(user, 7).unwrap());
        // The second time it is no longer news.
        assert!(!store.mute_thread(user, 7).unwrap());
        assert!(store.is_muted(user, 7).unwrap());
        assert!(store.unmute_thread(user, 7).unwrap());
        assert!(!store.unmute_thread(user, 7).unwrap());
        assert!(!store.is_muted(user, 7).unwrap());
    }
}
