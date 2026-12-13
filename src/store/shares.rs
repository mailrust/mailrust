// SPDX-License-Identifier: AGPL-3.0-only
//! Files shared by link.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone)]
pub struct Share {
    pub id: i64,
    pub name: String,
    pub mime: String,
    pub path: String,
}

/// How long a link lives.
///
/// A month: enough for the recipient to download even from a holiday, and
/// not so long that the disk piles up forgotten files for years.
const LIFETIME: i64 = 30 * 86_400;

impl Store {
    pub fn add_share(
        &self,
        user_id: i64,
        name: &str,
        mime: &str,
        size: i64,
        path: &str,
    ) -> Result<String> {
        let token = format!("{:x}", uuid::Uuid::new_v4().as_u128());

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO shares (user_id, token, name, mime, size, path, created_at, expires_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![user_id, token, name, mime, size, path, now(), now() + LIFETIME],
            )
            .context("could not save the file link")?;
            Ok(())
        })?;

        Ok(token)
    }

    /// The file behind a link. An expired one is not served: the expiry is a promise.
    pub fn share_by_token(&self, token: &str) -> Result<Option<Share>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, name, mime, path FROM shares
                     WHERE token = ?1 AND expires_at > ?2",
                    params![token, now()],
                    |row| {
                        Ok(Share {
                            id: row.get(0)?,
                            name: row.get(1)?,
                            mime: row.get(2)?,
                            path: row.get(3)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Adds the path after the file is on disk.
    ///
    /// Written in two steps: the file name on disk is the link key itself, and
    /// the key is born together with the row.
    pub fn set_share_path(&self, token: &str, path: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE shares SET path = ?1 WHERE token = ?2",
                params![path, token],
            )?;
            Ok(())
        })
    }

    pub fn count_download(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE shares SET downloads = downloads + 1 WHERE id = ?1",
                params![id],
            )?;
            Ok(())
        })
    }

    /// Expired links together with their paths: to remove the files too.
    pub fn expired_shares(&self) -> Result<Vec<(i64, String)>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT id, path FROM shares WHERE expires_at <= ?1")?;
            let rows = stmt.query_map(params![now()], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn forget_share(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM shares WHERE id = ?1", params![id])?;
            Ok(())
        })
    }
}
