// SPDX-License-Identifier: AGPL-3.0-only
//! OpenPGP keys.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;
use crate::crypto::MasterKey;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone)]
pub struct PgpKey {
    pub id: i64,
    pub email: String,
    pub label: String,
    pub fingerprint: String,
    pub public_key: String,
    /// Whether this key is ours, that is, whether it has a secret part.
    pub own: bool,
}

impl Store {
    pub fn list_pgp_keys(&self, user_id: i64) -> Result<Vec<PgpKey>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, email, label, fingerprint, public_key, secret_key IS NOT NULL
                 FROM pgp_keys WHERE user_id = ?1
                 ORDER BY secret_key IS NULL, email",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok(PgpKey {
                    id: row.get(0)?,
                    email: row.get(1)?,
                    label: row.get(2)?,
                    fingerprint: row.get(3)?,
                    public_key: row.get(4)?,
                    own: row.get::<_, i64>(5)? != 0,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Our own pair for an address: it signs and reads incoming mail.
    pub fn own_pgp_key(&self, key: &MasterKey, user_id: i64, email: &str) -> Result<Option<(String, String)>> {
        let found: Option<(String, Vec<u8>)> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT public_key, secret_key FROM pgp_keys
                     WHERE user_id = ?1 AND email = ?2 AND secret_key IS NOT NULL
                     LIMIT 1",
                    params![user_id, email],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })?;

        match found {
            Some((public, sealed)) => Ok(Some((public, key.open_str(&sealed)?))),
            None => Ok(None),
        }
    }

    /// All our secret keys.
    ///
    /// For reading incoming mail: an email may be encrypted to any of our
    /// keys, including an old one.
    pub fn own_secrets(&self, key: &MasterKey, user_id: i64) -> Result<Vec<String>> {
        let sealed: Vec<Vec<u8>> = self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT secret_key FROM pgp_keys
                 WHERE user_id = ?1 AND secret_key IS NOT NULL",
            )?;
            let rows = stmt.query_map(params![user_id], |row| row.get::<_, Vec<u8>>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;

        Ok(sealed.iter().filter_map(|s| key.open_str(s).ok()).collect())
    }

    /// The recipient's public key: whether there is someone to encrypt to.
    pub fn public_key_for(&self, user_id: i64, email: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT public_key FROM pgp_keys
                     WHERE user_id = ?1 AND email = ?2
                     ORDER BY secret_key IS NULL LIMIT 1",
                    params![user_id, email.trim().to_lowercase()],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub fn add_pgp_key(
        &self,
        key: &MasterKey,
        user_id: i64,
        email: &str,
        label: &str,
        fingerprint: &str,
        public_key: &str,
        secret_key: Option<&str>,
    ) -> Result<()> {
        let sealed = match secret_key {
            Some(text) => Some(key.seal_str(text)?),
            None => None,
        };

        self.with_conn(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO pgp_keys
                     (user_id, email, label, fingerprint, public_key, secret_key, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    user_id,
                    email.trim().to_lowercase(),
                    label,
                    fingerprint,
                    public_key,
                    sealed,
                    now()
                ],
            )
            .context("could not save the key")?;
            Ok(())
        })
    }

    pub fn delete_pgp_key(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM pgp_keys WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            Ok(())
        })
    }
}
