// SPDX-License-Identifier: AGPL-3.0-only
//! A person's passkeys: the public halves and when they were used.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// How many keys one person may have: nobody has that many devices,
/// and a list without a limit is a gift to a script.
pub const PASSKEYS_MAX: i64 = 20;

/// A passkey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passkey {
    pub id: i64,
    pub user_id: i64,
    pub cred_id: String,
    /// Key type: `passkey::ES256` or `passkey::RS256`.
    pub alg: i64,
    pub public_key: String,
    pub sign_count: u32,
    pub name: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

const ROW: &str = "id, user_id, cred_id, alg, public_key, sign_count, name, created_at, last_used_at";

fn read(row: &rusqlite::Row) -> rusqlite::Result<Passkey> {
    Ok(Passkey {
        id: row.get(0)?,
        user_id: row.get(1)?,
        cred_id: row.get(2)?,
        alg: row.get(3)?,
        public_key: row.get(4)?,
        sign_count: row.get::<_, i64>(5)?.clamp(0, i64::from(u32::MAX)) as u32,
        name: row.get(6)?,
        created_at: row.get(7)?,
        last_used_at: row.get(8)?,
    })
}

impl Store {
    /// A person's keys in the order they were added.
    pub fn passkeys(&self, user_id: i64) -> Result<Vec<Passkey>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {ROW} FROM passkeys WHERE user_id = ?1 ORDER BY id"))?;
            let rows = stmt.query_map(params![user_id], read)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A key by the id the device names it with, whoever it belongs to:
    /// at sign-in we do not know the person yet, the key itself names them.
    pub fn passkey_by_cred(&self, cred_id: &str) -> Result<Option<Passkey>> {
        self.with_conn(|conn| Ok(conn.query_row(&format!("SELECT {ROW} FROM passkeys WHERE cred_id = ?1"), params![cred_id], read).optional()?))
    }

    /// Records a person's new key.
    pub fn add_passkey(&self, user_id: i64, cred_id: &str, alg: i64, public_key: &str, sign_count: u32, name: &str) -> Result<i64> {
        let name: String = name.trim().chars().take(60).collect();
        anyhow::ensure!(!cred_id.trim().is_empty() && cred_id.len() <= 1400, crate::i18n::told("told_passkey_bad"));
        self.with_conn(|conn| {
            let have: i64 = conn.query_row("SELECT count(*) FROM passkeys WHERE user_id = ?1", params![user_id], |row| row.get(0))?;
            anyhow::ensure!(have < PASSKEYS_MAX, crate::i18n::told("told_passkey_many"));
            // The same key is not recorded twice, neither for oneself nor for another.
            let taken: Option<i64> = conn.query_row("SELECT id FROM passkeys WHERE cred_id = ?1", params![cred_id], |row| row.get(0)).optional()?;
            anyhow::ensure!(taken.is_none(), crate::i18n::told("told_passkey_known"));
            conn.execute(
                "INSERT INTO passkeys (user_id, cred_id, alg, public_key, sign_count, name, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![user_id, cred_id, alg, public_key, i64::from(sign_count), name, now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Signed in with a key: remember when and the device's new counter.
    pub fn touch_passkey(&self, id: i64, sign_count: u32) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE passkeys SET sign_count = ?1, last_used_at = ?2 WHERE id = ?3", params![i64::from(sign_count), now(), id])?;
            Ok(())
        })
    }

    /// Renames a person's key.
    pub fn rename_passkey(&self, user_id: i64, id: i64, name: &str) -> Result<bool> {
        let name: String = name.trim().chars().take(60).collect();
        self.with_conn(|conn| Ok(conn.execute("UPDATE passkeys SET name = ?1 WHERE id = ?2 AND user_id = ?3", params![name, id, user_id])? == 1))
    }

    /// Removes all of a person's keys: the administrator reset their password,
    /// so earlier ways of signing in are not trusted, whoever's they were.
    pub fn drop_user_passkeys(&self, user_id: i64) -> Result<usize> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM passkeys WHERE user_id = ?1", params![user_id])?))
    }

    /// Removes a person's key. Returns the removed one.
    pub fn drop_passkey(&self, user_id: i64, id: i64) -> Result<Option<Passkey>> {
        self.with_conn(|conn| {
            let found = conn.query_row(&format!("SELECT {ROW} FROM passkeys WHERE id = ?1 AND user_id = ?2"), params![id, user_id], read).optional()?;
            if found.is_some() {
                conn.execute("DELETE FROM passkeys WHERE id = ?1 AND user_id = ?2", params![id, user_id])?;
            }
            Ok(found)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    #[test]
    fn keys_are_added_and_removed_only_by_their_person() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();

        let phone = store.add_passkey(derek, "cred-phone", -7, "key-1", 0, "  Phone  ").unwrap();
        let laptop = store.add_passkey(derek, "cred-laptop", -257, "key-2", 3, "").unwrap();
        assert_eq!(store.passkeys(derek).unwrap().iter().map(|k| (k.name.as_str(), k.alg, k.sign_count)).collect::<Vec<_>>(), vec![("Phone", -7, 0), ("", -257, 3)]);
        assert!(store.passkeys(olga).unwrap().is_empty());

        // The same key cannot be added a second time, neither for oneself nor for another.
        assert!(store.add_passkey(derek, "cred-phone", -7, "key-1", 0, "again").is_err());
        assert!(store.add_passkey(olga, "cred-phone", -7, "key-1", 0, "someone else's").is_err());
        assert!(store.add_passkey(olga, "  ", -7, "key", 0, "empty").is_err());

        // At sign-in the key itself names the person.
        let found = store.passkey_by_cred("cred-laptop").unwrap().unwrap();
        assert_eq!((found.id, found.user_id, found.alg, found.last_used_at), (laptop, derek, -257, None));
        assert!(store.passkey_by_cred("no such key").unwrap().is_none());
        store.touch_passkey(laptop, 9).unwrap();
        let used = store.passkey_by_cred("cred-laptop").unwrap().unwrap();
        assert!(used.sign_count == 9 && used.last_used_at.is_some());

        // Someone else's key cannot be renamed or removed.
        assert!(!store.rename_passkey(olga, phone, "mine").unwrap() && store.drop_passkey(olga, phone).unwrap().is_none());
        assert!(store.rename_passkey(derek, phone, "Work phone").unwrap());
        assert_eq!(store.drop_passkey(derek, phone).unwrap().unwrap().name, "Work phone");
        assert_eq!(store.passkeys(derek).unwrap().len(), 1);

        // Resetting a person removes all their keys, and only theirs.
        let other = store.add_passkey(olga, "cred-olga", -7, "key-3", 0, "Olga's").unwrap();
        assert_eq!(store.drop_user_passkeys(derek).unwrap(), 1);
        assert!(store.passkeys(derek).unwrap().is_empty() && store.passkeys(olga).unwrap()[0].id == other);
        store.add_passkey(derek, "cred-laptop", -257, "key-2", 3, "").unwrap();

        // The limit: nobody has that many devices.
        for n in 0..PASSKEYS_MAX - 1 {
            store.add_passkey(derek, &format!("cred-{n}"), -7, "k", 0, "").unwrap();
        }
        assert!(store.add_passkey(derek, "cred-over", -7, "k", 0, "").is_err());
        // The person was deleted: their keys are gone.
        store.delete_user(derek).unwrap();
        assert!(store.passkey_by_cred("cred-laptop").unwrap().is_none());
    }
}
