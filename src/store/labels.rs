// SPDX-License-Identifier: AGPL-3.0-only
//! Labels.
//!
//! A label's name and colour live here, but an email's membership in a label lives on the mail
//! server, in IMAP user flags. The reason is that our database is
//! disposable: it can be wiped and will rebuild from the mail. Labels
//! written only into it would vanish then, while labels written into IMAP
//! come back with the emails and survive moving an email between folders,
//! because the flags travel with it.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;

/// A label as the person sees it.
#[derive(Debug, Clone, Default)]
pub struct Label {
    pub id: i64,
    pub name: String,
    /// The IMAP flag under which the label lives on the server.
    pub keyword: String,
}

/// The label palette: the same muted tones as mailboxes: there is exactly one bright colour
/// in the interface, and it is taken by unread.
const COLORS: [&str; 8] = [
    "#6f8fa8", "#8a9a6b", "#a58a5f", "#7d7fa8", "#6fa090", "#a07f8a", "#8b8f96", "#9a8b6f",
];

/// The IMAP flag for a label.
///
/// Not the name and not a transliteration: a flag must be an ASCII atom without spaces, while labels
/// are called "April invoices". The row number is short, does not change when
/// the label is renamed and breaks on no server.
pub fn keyword_of(id: i64) -> String {
    format!("mrL{id}")
}

/// The reverse: our label's number from a server flag.
pub fn label_id_of(keyword: &str) -> Option<i64> {
    keyword.strip_prefix("mrL")?.parse().ok()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Store {
    /// Creates a label. A repeated name does not create a second one: the existing one is returned.
    pub fn create_label(&self, user_id: i64, name: &str) -> Result<i64> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_label_name"));

        self.with_conn(|conn| {
            let existing: Option<i64> = conn
                .query_row(
                    "SELECT id FROM labels WHERE user_id = ?1 AND name = ?2",
                    params![user_id, name],
                    |row| row.get(0),
                )
                .optional()?;

            if let Some(id) = existing {
                return Ok(id);
            }

            let count: i64 = conn.query_row(
                "SELECT count(*) FROM labels WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )?;
            let color = COLORS[count as usize % COLORS.len()];

            conn.execute(
                "INSERT INTO labels (user_id, name, color, sort_order, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![user_id, name, color, count, now()],
            )
            .context("could not create the label")?;

            Ok(conn.last_insert_rowid())
        })
    }

    pub fn list_labels(&self, user_id: i64) -> Result<Vec<Label>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name FROM labels WHERE user_id = ?1 ORDER BY sort_order, id",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                let id: i64 = row.get(0)?;
                Ok(Label {
                    id,
                    name: row.get(1)?,
                    keyword: keyword_of(id),
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn get_label(&self, user_id: i64, id: i64) -> Result<Option<Label>> {
        Ok(self.list_labels(user_id)?.into_iter().find(|l| l.id == id))
    }

    /// Removes a label from the list.
    ///
    /// The flags in the mail stay: removing them would mean walking all
    /// mailboxes, and by then the emails may be anywhere. A flag without a label
    /// is harmless: it simply stops showing.
    pub fn delete_label(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM labels WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            Ok(())
        })
    }

    pub fn rename_label(&self, user_id: i64, id: i64, name: &str) -> Result<()> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_label_name"));
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE labels SET name = ?1 WHERE id = ?2 AND user_id = ?3",
                params![name, id, user_id],
            )?;
            Ok(())
        })
    }

    /// How many emails are under each label.
    ///
    /// Counted by the email's keyword string. There is no index on it and cannot
    /// be: it is a list, but the counter is taken once per rail render,
    /// not per email.
    pub fn label_counts(&self, user_id: i64) -> Result<Vec<(i64, i64)>> {
        let labels = self.list_labels(user_id)?;
        let mut out = Vec::with_capacity(labels.len());

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT count(*)
                 FROM messages m
                 JOIN account_access acc ON acc.account_id = m.account_id AND acc.user_id = ?1
                 WHERE ' ' || m.keywords || ' ' LIKE '% ' || ?2 || ' %'",
            )?;

            for label in &labels {
                let count: i64 =
                    stmt.query_row(params![user_id, label.keyword], |row| row.get(0))?;
                out.push((label.id, count));
            }
            Ok(())
        })?;

        Ok(out)
    }
}
