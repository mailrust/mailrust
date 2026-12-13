// SPDX-License-Identifier: AGPL-3.0-only
//! Push subscriptions and signing keys.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;
use crate::crypto::MasterKey;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Store {
    /// Signing keys. Created on first use and kept forever:
    /// changing the keys turns off notifications on every already subscribed
    /// device at once.
    pub fn push_keys(&self, key: &MasterKey) -> Result<(String, String)> {
        let found: Option<(String, Vec<u8>)> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT public_key, secret_key FROM push_keys WHERE id = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })?;

        if let Some((public, sealed)) = found {
            return Ok((public, key.open_str(&sealed)?));
        }

        let keys = crate::push::new_keys()?;
        let sealed = key.seal_str(&keys.secret)?;

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO push_keys (id, public_key, secret_key, created_at)
                 VALUES (1, ?1, ?2, ?3)",
                params![keys.public, sealed, now()],
            )?;
            Ok(())
        })?;

        tracing::info!("push notification keys created");
        Ok((keys.public, keys.secret))
    }

    /// Remembers a device's subscription.
    pub fn add_push_sub(
        &self,
        user_id: i64,
        endpoint: &str,
        p256dh: &str,
        auth: &str,
        agent: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO push_subs (user_id, endpoint, p256dh, auth, agent, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6)
                 ON CONFLICT (endpoint) DO UPDATE SET
                     user_id = excluded.user_id,
                     p256dh  = excluded.p256dh,
                     auth    = excluded.auth,
                     agent   = excluded.agent",
                params![user_id, endpoint, p256dh, auth, agent, now()],
            )?;
            Ok(())
        })
    }

    pub fn push_subs(&self, user_id: i64) -> Result<Vec<(i64, crate::push::Subscription)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, endpoint, p256dh, auth FROM push_subs WHERE user_id = ?1",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok((
                    row.get(0)?,
                    crate::push::Subscription {
                        endpoint: row.get(1)?,
                        p256dh: row.get(2)?,
                        auth: row.get(3)?,
                    },
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Whom it makes sense to notify: users with at least one subscription.
    pub fn users_with_push(&self) -> Result<Vec<i64>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT DISTINCT user_id FROM push_subs")?;
            let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn touch_push_sub(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE push_subs SET seen_at = ?1 WHERE id = ?2",
                params![now(), id],
            )?;
            Ok(())
        })
    }

    /// Removes a subscription that no longer exists.
    pub fn drop_push_sub(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM push_subs WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

}
