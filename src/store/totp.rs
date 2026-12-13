// SPDX-License-Identifier: AGPL-3.0-only
//! The second factor: the secret and backup codes.
//!
//! The secret is encrypted with the master key: a database carried off whole will not
//! produce codes without the key. Backup codes are stored as hashes, like passwords: they
//! are shown to the person once, when turning it on.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;
use crate::crypto::MasterKey;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Store {
    /// Whether the second factor is on. Asked on every sign-in, so
    /// the query is cheap and needs no decryption.
    pub fn totp_enabled(&self, user_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            let found: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT totp_secret FROM users WHERE id = ?1",
                    params![user_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(found.map(|s| !s.is_empty()).unwrap_or(false))
        })
    }

    pub fn totp_secret(&self, key: &MasterKey, user_id: i64) -> Result<Option<String>> {
        let sealed: Option<Vec<u8>> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT totp_secret FROM users WHERE id = ?1",
                    params![user_id],
                    |row| row.get::<_, Option<Vec<u8>>>(0),
                )
                .optional()?
                .flatten())
        })?;

        match sealed {
            Some(bytes) if !bytes.is_empty() => Ok(Some(key.open_str(&bytes)?)),
            _ => Ok(None),
        }
    }

    /// Turns the second factor on and issues backup codes.
    ///
    /// Old codes are erased: turning it on means a new set, otherwise after
    /// a reset the database would keep codes from the previous phone.
    pub fn enable_totp(&self, key: &MasterKey, user_id: i64, secret: &str) -> Result<Vec<String>> {
        let sealed = key.seal_str(secret)?;
        let codes = crate::totp::recovery_codes(10)?;
        let hashes: Vec<String> = codes
            .iter()
            .map(|c| hash_code(&crate::totp::normalize_recovery(c)))
            .collect();

        self.with_conn(|conn| {
            conn.execute(
                "UPDATE users SET totp_secret = ?1 WHERE id = ?2",
                params![sealed, user_id],
            )
            .context("could not turn on the second factor")?;
            conn.execute("DELETE FROM totp_recovery WHERE user_id = ?1", params![user_id])?;
            for hash in &hashes {
                conn.execute(
                    "INSERT INTO totp_recovery (user_id, code_hash, created_at) VALUES (?1,?2,?3)",
                    params![user_id, hash, now()],
                )?;
            }
            Ok(())
        })?;

        Ok(codes)
    }

    pub fn disable_totp(&self, user_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE users SET totp_secret = NULL WHERE id = ?1",
                params![user_id],
            )?;
            conn.execute("DELETE FROM totp_recovery WHERE user_id = ?1", params![user_id])?;
            Ok(())
        })
    }

    /// Spends a backup code.
    ///
    /// A code is single-use: it is marked used in the same query that
    /// found it, otherwise two simultaneous sign-ins would pass with one code.
    pub fn spend_recovery(&self, user_id: i64, input: &str) -> Result<bool> {
        let hash = hash_code(&crate::totp::normalize_recovery(input));
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE totp_recovery SET used_at = ?1
                 WHERE id = (SELECT id FROM totp_recovery
                             WHERE user_id = ?2 AND code_hash = ?3 AND used_at IS NULL
                             LIMIT 1)",
                params![now(), user_id, hash],
            )?;
            Ok(changed > 0)
        })
    }

    /// How many backup codes are left unspent: this number is worth showing.
    pub fn recovery_left(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM totp_recovery WHERE user_id = ?1 AND used_at IS NULL",
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }
}

/// The hash of a backup code.
///
/// Argon2 is overkill here: a code has twenty random bits per character and cannot be
/// brute-forced, unlike a human password. All that matters is that the database does not
/// hold the code itself.
fn hash_code(code: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"mailrust-recovery:");
    hasher.update(code.as_bytes());
    hex::encode(hasher.finalize())
}

impl Store {
    /// Remembers that the password matched and waits for the code.
    pub fn start_totp_login(&self, user_id: i64, user_agent: &str) -> Result<String> {
        let token = format!("{:x}", uuid::Uuid::new_v4().as_u128());
        self.with_conn(|conn| {
            // Expired rows are cleaned along the way: waiting for a code longer than ten minutes
            // makes no sense, and the garbage would pile up forever.
            conn.execute(
                "DELETE FROM totp_pending WHERE created_at < ?1",
                params![now() - 600],
            )?;
            conn.execute(
                "INSERT INTO totp_pending (token, user_id, user_agent, created_at)
                 VALUES (?1,?2,?3,?4)",
                params![token, user_id, user_agent, now()],
            )?;
            Ok(())
        })?;
        Ok(token)
    }

    /// Who is waiting to enter a code. Expired ones are not returned.
    pub fn pending_totp(&self, token: &str) -> Result<Option<(i64, String)>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT user_id, user_agent FROM totp_pending
                     WHERE token = ?1 AND created_at > ?2",
                    params![token, now() - 600],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
    }

    pub fn finish_totp_login(&self, token: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM totp_pending WHERE token = ?1", params![token])?;
            Ok(())
        })
    }
}
