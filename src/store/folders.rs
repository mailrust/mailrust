// SPDX-License-Identifier: AGPL-3.0-only
//! Folders: saving the list and tracking uid_validity.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;
use super::models::FolderRole;

#[derive(Debug, Clone)]
pub struct Folder {
    pub id: i64,
    pub path: String,
    pub role: Option<FolderRole>,
}

/// What happened to a folder when it was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderSync {
    /// A new folder, no emails in the database.
    Created,
    /// The folder existed, the cache is valid: continue sync from the last UID.
    Unchanged,
    /// The server changed uid_validity: every stored UID points nowhere.
    /// The folder cache was reset and has to be indexed again.
    Reset,
}

impl Store {
    /// Creates a folder or updates it.
    ///
    /// Protection against IMAP's main trap lives here. An email's UID is unique only
    /// within one uid_validity value. The server may change it,
    /// for example when the folder was recreated. Clients that do not check this
    /// start showing duplicates and ghost emails. On a change we simply
    /// throw away the folder cache: it means nothing any more.
    pub fn upsert_folder(
        &self,
        account_id: i64,
        path: &str,
        display_name: &str,
        delimiter: &str,
        role: Option<FolderRole>,
        selectable: bool,
        uid_validity: Option<u32>,
    ) -> Result<(i64, FolderSync)> {
        self.with_conn(|conn| {
            let existing: Option<(i64, Option<i64>)> = conn
                .query_row(
                    "SELECT id, uid_validity FROM folders WHERE account_id = ?1 AND path = ?2",
                    params![account_id, path],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;

            let uid_validity = uid_validity.map(|v| v as i64);

            match existing {
                None => {
                    conn.execute(
                        "INSERT INTO folders
                           (account_id, path, display_name, delimiter, role, selectable, uid_validity)
                         VALUES (?1,?2,?3,?4,?5,?6,?7)",
                        params![
                            account_id,
                            path,
                            display_name,
                            delimiter,
                            role.map(|r| r.as_str()),
                            selectable as i64,
                            uid_validity,
                        ],
                    )
                    .context("could not save the folder")?;
                    Ok((conn.last_insert_rowid(), FolderSync::Created))
                }

                Some((id, old_validity)) => {
                    let reset = match (old_validity, uid_validity) {
                        (Some(old), Some(new)) => old != new,
                        // Unknown before, known now: that is not a reset.
                        (None, Some(_)) => false,
                        _ => false,
                    };

                    if reset {
                        tracing::warn!(
                            "folder {path}: the server changed uid_validity {:?} → {:?}, \
                             resetting the cache and indexing again",
                            old_validity,
                            uid_validity
                        );
                        // FTS is cleaned separately: virtual tables have no
                        // foreign keys, a cascade will not reach it.
                        conn.execute(
                            "DELETE FROM messages_fts WHERE rowid IN
                               (SELECT id FROM messages WHERE folder_id = ?1)",
                            params![id],
                        )?;
                        conn.execute("DELETE FROM messages WHERE folder_id = ?1", params![id])?;
                        // Sync marks referred to the old numbering.
                        conn.execute(
                            "UPDATE folders SET uid_next = NULL, highest_modseq = NULL WHERE id = ?1",
                            params![id],
                        )?;
                    }

                    conn.execute(
                        "UPDATE folders SET display_name = ?1, delimiter = ?2, role = ?3,
                                            selectable = ?4, uid_validity = ?5
                         WHERE id = ?6",
                        params![
                            display_name,
                            delimiter,
                            role.map(|r| r.as_str()),
                            selectable as i64,
                            uid_validity,
                            id,
                        ],
                    )?;

                    Ok((
                        id,
                        if reset {
                            FolderSync::Reset
                        } else {
                            FolderSync::Unchanged
                        },
                    ))
                }
            }
        })
    }

    /// The folder's sync marks: up to which UIDNEXT the set of emails is checked and which
    /// value of the change counter we saw last.
    ///
    /// By them sync understands that nothing happened in the folder since the last round,
    /// with one command, without going through the emails.
    pub fn folder_marks(&self, folder_id: i64) -> Result<(Option<i64>, Option<i64>)> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT uid_next, highest_modseq FROM folders WHERE id = ?1",
                    params![folder_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .unwrap_or((None, None)))
        })
    }

    pub fn set_folder_uid_next(&self, folder_id: i64, uid_next: Option<u32>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE folders SET uid_next = ?1 WHERE id = ?2",
                params![uid_next.map(i64::from), folder_id],
            )?;
            Ok(())
        })
    }

    pub fn set_folder_modseq(&self, folder_id: i64, modseq: Option<u64>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE folders SET highest_modseq = ?1 WHERE id = ?2",
                params![modseq.map(|m| m as i64), folder_id],
            )?;
            Ok(())
        })
    }

    /// The folder's number by its path on the server.
    pub fn folder_id_by_path(&self, account_id: i64, path: &str) -> Result<Option<i64>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id FROM folders WHERE account_id = ?1 AND path = ?2",
                    params![account_id, path],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// The largest UID we have already indexed.
    pub fn max_uid(&self, folder_id: i64) -> Result<u32> {
        self.with_conn(|conn| {
            let max: Option<i64> = conn.query_row(
                "SELECT max(uid) FROM messages WHERE folder_id = ?1",
                params![folder_id],
                |row| row.get(0),
            )?;
            Ok(max.unwrap_or(0) as u32)
        })
    }

    pub fn list_folders(&self, account_id: i64) -> Result<Vec<Folder>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, path, role
                 FROM folders WHERE account_id = ?1 ORDER BY sort_order, id",
            )?;
            let rows = stmt.query_map(params![account_id], |row| {
                Ok(Folder {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    role: row
                        .get::<_, Option<String>>(2)?
                        .and_then(|s| FolderRole::parse(&s)),
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Recounts the folder's counters from what is really in the index.
    /// Numbers from the server are not carried over: they drift from our cache
    /// while the folder is still syncing, and the user sees "5 unread"
    /// next to an empty list.
    pub fn refresh_folder_counts(&self, folder_id: i64) -> Result<(i64, i64)> {
        self.with_conn(|conn| {
            let total: i64 = conn.query_row(
                "SELECT count(*) FROM messages WHERE folder_id = ?1",
                params![folder_id],
                |row| row.get(0),
            )?;
            let unseen: i64 = conn.query_row(
                "SELECT count(*) FROM messages WHERE folder_id = ?1 AND (flags & 1) = 0",
                params![folder_id],
                |row| row.get(0),
            )?;
            conn.execute(
                "UPDATE folders SET total_count = ?1, unseen_count = ?2, last_sync_at = ?3
                 WHERE id = ?4",
                params![total, unseen, chrono::Utc::now().timestamp(), folder_id],
            )?;
            Ok((total, unseen))
        })
    }
}

impl Store {
    /// Forgets a folder together with its emails.
    ///
    /// Called after the folder was removed from the server: keeping its
    /// emails in search when the folder itself is gone means showing
    /// what cannot be opened.
    pub fn forget_folder(&self, folder_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            // The search index by hand: a cascade does not reach it.
            conn.execute(
                "DELETE FROM messages_fts WHERE rowid IN
                   (SELECT id FROM messages WHERE folder_id = ?1)",
                params![folder_id],
            )?;
            conn.execute("DELETE FROM messages WHERE folder_id = ?1", params![folder_id])?;
            conn.execute("DELETE FROM folders WHERE id = ?1", params![folder_id])?;
            Ok(())
        })
    }

    /// Custom folders: those the person created.
    ///
    /// The six system ones already stand in the navigation separately, and repeating them
    /// in a second list would show the same thing twice.
    pub fn custom_folders(&self, user_id: i64) -> Result<Vec<(i64, String, i64)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT f.id, f.display_name, f.unseen_count
                 FROM folders f
                 JOIN account_access acc ON acc.account_id = f.account_id AND acc.user_id = ?1
                 WHERE f.role IS NULL AND f.selectable = 1
                 ORDER BY lower_u(f.display_name)",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The folder was renamed on the server: rewrite the path for it and for everything
    /// inside. Emails stay with their folders: the folder number does not
    /// change, and there is no need to download them again.
    ///
    /// Nested folders are recognised by the start of the path: "Old/Inside" becomes
    /// "New/Inside". The separator is taken from the nested folder itself: without it
    /// "Old2" would pass for nested in "Old".
    pub fn rename_folder(&self, account_id: i64, from: &str, to: &str, name: &str) -> Result<()> {
        let head = from.chars().count() as i64;

        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE folders SET path = ?1 || substr(path, ?2)
                 WHERE account_id = ?3 AND substr(path, 1, ?2) = ?4 || delimiter",
                params![to, head + 1, account_id, from],
            )?;
            tx.execute(
                "UPDATE folders SET path = ?1, display_name = ?2 WHERE account_id = ?3 AND path = ?4",
                params![to, name, account_id, from],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// What the server separates this folder's path parts with.
    pub fn folder_delimiter(&self, folder_id: i64) -> Result<String> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row("SELECT delimiter FROM folders WHERE id = ?1", params![folder_id], |row| {
                    row.get::<_, String>(0)
                })
                .optional()?
                .unwrap_or_else(|| "/".into()))
        })
    }

    /// A folder by number, checking that the person has access to it.
    pub fn folder_of(&self, user_id: i64, folder_id: i64) -> Result<Option<(i64, String, String)>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT f.account_id, f.path, f.display_name
                     FROM folders f
                     JOIN account_access acc ON acc.account_id = f.account_id AND acc.user_id = ?1
                     WHERE f.id = ?2",
                    params![user_id, folder_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?)
        })
    }
}

impl Store {
    /// Removes a mailbox's folders that no longer exist on the server, together with their
    /// emails. Returns how many folders were removed.
    ///
    /// An empty list from the server is no reason to clean everything: a failure looks
    /// the same, and the price of a mistake would be a vanished mailbox.
    pub fn forget_stale_folders(&self, account_id: i64, live: &[&str]) -> Result<usize> {
        if live.is_empty() {
            return Ok(0);
        }

        self.with_conn(|conn| {
            let known: Vec<(i64, String)> = {
                let mut stmt = conn.prepare("SELECT id, path FROM folders WHERE account_id = ?1")?;
                let rows = stmt.query_map(params![account_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
                rows.collect::<rusqlite::Result<_>>()?
            };

            let mut gone = 0;
            for (id, path) in known {
                if live.contains(&path.as_str()) {
                    continue;
                }
                // The search index is cleaned by hand: a foreign key cascade
                // does not reach a virtual table.
                conn.execute(
                    "DELETE FROM messages_fts WHERE rowid IN
                       (SELECT id FROM messages WHERE folder_id = ?1)",
                    params![id],
                )?;
                conn.execute("DELETE FROM messages WHERE folder_id = ?1", params![id])?;
                conn.execute("DELETE FROM folders WHERE id = ?1", params![id])?;
                gone += 1;
            }
            Ok(gone)
        })
    }
}
