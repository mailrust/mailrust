// SPDX-License-Identifier: AGPL-3.0-only
//! Sign-in attempts: protection against password guessing.

use anyhow::Result;
use rusqlite::params;

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The window over which attempts are counted.
const WINDOW: i64 = 15 * 60;

/// How many failures in a row are tolerated.
///
/// Five: a person who forgot the keyboard layout or language fits in; guessing does not.
const LIMIT: i64 = 5;

/// How long sign-in is locked after the limit.
const LOCK: i64 = 15 * 60;

impl Store {
    /// Records an attempt. Successful ones too: they show that a sign-in happened.
    pub fn note_attempt(&self, ip: &str, login: &str, ok: bool) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO login_attempts (ip, login, at, ok) VALUES (?1,?2,?3,?4)",
                params![ip, login.trim().to_lowercase(), now(), ok as i64],
            )?;

            // Old rows are cleaned right here: a separate job for one table is
            // an extra part that will one day quietly stop working.
            conn.execute(
                "DELETE FROM login_attempts WHERE at < ?1",
                params![now() - 7 * 86_400],
            )?;
            Ok(())
        })
    }

    /// Whether sign-in is locked. Returns how many seconds to wait.
    ///
    /// After a successful sign-in the counter resets: only failures since the
    /// last success count, otherwise a person who made mistakes yesterday and the day before
    /// would one day hit a lock out of nowhere.
    pub fn login_locked(&self, ip: &str, login: &str) -> Result<i64> {
        let login = login.trim().to_lowercase();

        self.with_conn(|conn| {
            let mut worst = 0i64;

            for (field, value) in [("ip", ip), ("login", login.as_str())] {
                if value.is_empty() {
                    continue;
                }

                let sql = format!(
                    "SELECT count(*), coalesce(max(at), 0) FROM login_attempts
                     WHERE {field} = ?1 AND ok = 0 AND at > ?2
                       AND at > coalesce((SELECT max(at) FROM login_attempts
                                          WHERE {field} = ?1 AND ok = 1), 0)"
                );

                let (fails, last): (i64, i64) =
                    conn.query_row(&sql, params![value, now() - WINDOW], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;

                if fails >= LIMIT {
                    let left = LOCK - (now() - last);
                    if left > worst {
                        worst = left;
                    }
                }
            }

            Ok(worst.max(0))
        })
    }
}
