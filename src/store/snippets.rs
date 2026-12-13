// SPDX-License-Identifier: AGPL-3.0-only
//! Snippets for frequent replies.

use anyhow::{Context, Result};
use rusqlite::params;

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone)]
pub struct Snippet {
    pub id: i64,
    pub title: String,
    pub body: String,
    pub uses: i64,
}

impl Store {
    /// The list of snippets. Frequently used ones first: what is needed rises
    /// by itself, without sorting into folders.
    pub fn list_snippets(&self, user_id: i64) -> Result<Vec<Snippet>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, title, body, uses FROM snippets
                 WHERE user_id = ?1 ORDER BY uses DESC, lower_u(title)",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok(Snippet {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    body: row.get(2)?,
                    uses: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn add_snippet(&self, user_id: i64, title: &str, body: &str) -> Result<i64> {
        let title = title.trim();
        let body = body.trim();
        anyhow::ensure!(!title.is_empty(), crate::i18n::told("told_snippet_name"));
        anyhow::ensure!(!body.is_empty(), crate::i18n::told("told_snippet_empty"));

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO snippets (user_id, title, body, created_at) VALUES (?1,?2,?3,?4)",
                params![user_id, title, body, now()],
            )
            .context("could not save the snippet")?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// A snippet was inserted into an email: move it up the list.
    ///
    /// The counter is not for statistics: it is the sort order.
    pub fn use_snippet(&self, user_id: i64, id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE snippets SET uses = uses + 1 WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            Ok(conn
                .query_row(
                    "SELECT body FROM snippets WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .ok())
        })
    }

    pub fn delete_snippet(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM snippets WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            Ok(())
        })
    }

    pub fn rename_snippet(&self, user_id: i64, id: i64, title: &str, body: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE snippets SET title = ?1, body = ?2 WHERE id = ?3 AND user_id = ?4",
                params![title.trim(), body.trim(), id, user_id],
            )?;
            Ok(())
        })
    }
}
