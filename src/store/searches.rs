// SPDX-License-Identifier: AGPL-3.0-only
//! Saved searches, also known as smart folders.

use anyhow::{Context, Result};
use rusqlite::params;

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone)]
pub struct Search {
    pub id: i64,
    pub name: String,
    pub query: String,
}

impl Store {
    /// Saved searches, alphabetically: there are few of them, and each one's place in
    /// the list must stay the same instead of depending on yesterday.
    pub fn list_searches(&self, user_id: i64) -> Result<Vec<Search>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, query FROM searches
                 WHERE user_id = ?1 ORDER BY lower_u(name)",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok(Search {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    query: row.get(2)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn add_search(&self, user_id: i64, name: &str, query: &str) -> Result<i64> {
        let name = name.trim();
        let query = query.trim().trim_start_matches('?');
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_search_name"));
        anyhow::ensure!(!query.is_empty(), crate::i18n::told("told_search_empty"));

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO searches (user_id, name, query, created_at) VALUES (?1,?2,?3,?4)",
                params![user_id, name, query, now()],
            )
            .context("could not save the search")?;
            Ok(conn.last_insert_rowid())
        })
    }


    pub fn delete_search(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM searches WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            Ok(())
        })
    }
}
