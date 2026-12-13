// SPDX-License-Identifier: AGPL-3.0-only
//! Audit log and retention terms.
//!
//! The log answers the question asked first in a shared installation
//! after any trouble: "who did this and when". It is written as one line
//! per action (who, what, on what, from which address) and never edited.
//!
//! Retention terms are three numbers for the whole installation: after how many days to empty
//! the bin, spam and the log itself. Zero means never.

use anyhow::Result;
use rusqlite::params;

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// How many days the log is kept if the administrator did not say otherwise.
pub const AUDIT_DAYS: i64 = 365;

/// A log entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: i64,
    pub user_id: Option<i64>,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: String,
    pub ip: String,
    pub created_at: i64,
}

/// A log filter.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Only this person's actions.
    pub user_id: Option<i64>,
    /// Only these actions (a group of actions expanded into a list). Empty means all.
    pub actions: Vec<String>,
    /// A word in the name, subject or details.
    pub query: String,
    /// Entries older than this number, for "more".
    pub before: Option<i64>,
}

impl Filter {
    fn parts(&self) -> (String, Vec<rusqlite::types::Value>) {
        let mut conds = String::from("WHERE 1=1 ");
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(user_id) = self.user_id {
            conds.push_str("AND user_id = ? ");
            values.push(user_id.into());
        }
        if !self.actions.is_empty() {
            conds.push_str(&format!("AND action IN ({}) ", vec!["?"; self.actions.len()].join(",")));
            values.extend(self.actions.iter().map(|action| action.clone().into()));
        }
        let query = self.query.trim().to_lowercase();
        if !query.is_empty() {
            conds.push_str(
                "AND (lower_u(actor) LIKE ? ESCAPE '\\' OR lower_u(target) LIKE ? ESCAPE '\\' \
                 OR lower_u(detail) LIKE ? ESCAPE '\\' OR ip LIKE ? ESCAPE '\\') ",
            );
            // Wildcard characters in the person's word are just characters.
            let like = format!("%{}%", query.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
            for _ in 0..4 {
                values.push(like.clone().into());
            }
        }
        (conds, values)
    }
}

/// Retention terms in days; zero means never.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keep {
    pub trash_days: i64,
    pub junk_days: i64,
    pub audit_days: i64,
}

/// The largest term that can be set: ten years.
const MAX_DAYS: i64 = 3650;

impl Store {
    // ── Log ──────────────────────────────────────────────────────────

    /// Records an action.
    pub fn audit_add(&self, user_id: Option<i64>, actor: &str, action: &str, target: &str, detail: &str, ip: &str) -> Result<()> {
        let cut = |text: &str, max: usize| -> String { text.trim().chars().take(max).collect() };
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO audit_log (user_id, actor, action, target, detail, ip, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![user_id, cut(actor, 80), action, cut(target, 200), cut(detail, 500), cut(ip, 64), now()],
            )?;
            Ok(())
        })
    }

    /// Log entries, newest first.
    pub fn audit_list(&self, filter: &Filter, limit: i64) -> Result<Vec<Entry>> {
        let (mut conds, mut values) = filter.parts();
        if let Some(before) = filter.before {
            conds.push_str("AND id < ? ");
            values.push(before.into());
        }
        values.push(limit.into());
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT id, user_id, actor, action, target, detail, ip, created_at FROM audit_log {conds}
                 ORDER BY id DESC LIMIT ?"
            ))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
                Ok(Entry {
                    id: row.get(0)?,
                    user_id: row.get(1)?,
                    actor: row.get(2)?,
                    action: row.get(3)?,
                    target: row.get(4)?,
                    detail: row.get(5)?,
                    ip: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many entries match this filter, without "more".
    pub fn audit_count(&self, filter: &Filter) -> Result<i64> {
        let (conds, values) = filter.parts();
        self.with_conn(|conn| Ok(conn.query_row(&format!("SELECT count(*) FROM audit_log {conds}"), rusqlite::params_from_iter(values), |row| row.get(0))?))
    }

    /// Erases log entries older than the given minute.
    pub fn forget_old_audit(&self, before: i64) -> Result<usize> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM audit_log WHERE created_at < ?1", params![before])?))
    }

    // ── Retention ──────────────────────────────────────────────────

    fn keep_days(&self, key: &str, default: i64) -> i64 {
        self.with_conn(|conn| {
            Ok(rusqlite::OptionalExtension::optional(conn.query_row(
                "SELECT value FROM settings WHERE user_id IS NULL AND key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            ))?)
        })
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map(|days| days.clamp(0, MAX_DAYS))
        .unwrap_or(default)
    }

    /// The installation's retention terms. The bin and spam are not emptied by default:
    /// the client has no right to erase someone else's mail without being asked.
    pub fn keep(&self) -> Keep {
        Keep {
            trash_days: self.keep_days("keep_trash_days", 0),
            junk_days: self.keep_days("keep_junk_days", 0),
            audit_days: self.keep_days("keep_audit_days", AUDIT_DAYS),
        }
    }

    /// Saves the retention terms.
    pub fn set_keep(&self, keep: Keep) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            for (key, days) in [("keep_trash_days", keep.trash_days), ("keep_junk_days", keep.junk_days), ("keep_audit_days", keep.audit_days)] {
                tx.execute("DELETE FROM settings WHERE user_id IS NULL AND key = ?1", params![key])?;
                tx.execute(
                    "INSERT INTO settings (user_id, key, value) VALUES (NULL, ?1, ?2)",
                    params![key, days.clamp(0, MAX_DAYS).to_string()],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Emails that stayed in the folder longer than the term: our number and the number
    /// on the server. In batches: they have to be erased over the network.
    pub fn expired_in_folder(&self, folder_id: i64, before: i64, limit: i64) -> Result<Vec<(i64, u32)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, uid FROM messages WHERE folder_id = ?1 AND coalesce(filed_at, indexed_at) < ?2 ORDER BY uid LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![folder_id, before, limit], |row| Ok((row.get(0)?, row.get::<_, i64>(1)? as u32)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // ── Console: installation numbers ────────────────────────────────────────

    /// How many emails are in each mailbox's index and how much they weigh.
    pub fn mail_by_account(&self) -> Result<std::collections::HashMap<i64, (i64, i64)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT account_id, count(*), coalesce(sum(size), 0) FROM messages GROUP BY account_id")?;
            let rows = stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The installation's people with what the console knows about them: when they signed in,
    /// whether the second factor is on, how many open sessions.
    pub fn people_overview(&self) -> Result<Vec<(i64, String, bool, bool, bool, Option<i64>, i64)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT u.id, u.login, u.role = 'admin', u.is_active = 1, u.totp_secret IS NOT NULL, u.last_login_at,
                        (SELECT count(*) FROM sessions s WHERE s.user_id = u.id AND s.expires_at > ?1)
                 FROM users u ORDER BY u.login",
            )?;
            let rows = stmt.query_map(params![now()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Queues as of now: emails waiting to be sent and stuck; webhook
    /// messages waiting for a retry.
    pub fn queues_overview(&self) -> Result<(i64, i64, i64)> {
        self.with_conn(|conn| {
            let outbox = |status: &str| -> rusqlite::Result<i64> {
                conn.query_row("SELECT count(*) FROM outbox WHERE status = ?1", params![status], |row| row.get(0))
            };
            let hooks: i64 = conn.query_row("SELECT count(*) FROM webhook_calls WHERE next_at IS NOT NULL", [], |row| row.get(0))?;
            Ok((outbox("waiting")? + outbox("sending")?, outbox("failed")?, hooks))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    #[test]
    fn the_log_is_written_one_line_per_action_and_filtered() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();

        store.audit_add(Some(derek), "derek", "login", "", "", "203.0.113.7").unwrap();
        store.audit_add(Some(derek), "derek", "access_granted", "info@fornax.test", "olga · work", "203.0.113.7").unwrap();
        store.audit_add(Some(olga), "olga", "login", "", "", "198.51.100.9").unwrap();
        store.audit_add(None, "", "login_failed", "", "admin", "192.0.2.50").unwrap();
        store.audit_add(Some(olga), "olga", "mail_purged", "info@fornax.test", "3", "198.51.100.9").unwrap();

        let all = store.audit_list(&Filter::default(), 50).unwrap();
        assert_eq!(all.iter().map(|e| e.action.as_str()).collect::<Vec<_>>(),
                   vec!["mail_purged", "login_failed", "login", "access_granted", "login"], "newest first");
        assert_eq!(store.audit_count(&Filter::default()).unwrap(), 5);

        // Filter: person, actions, word.
        let hers = Filter { user_id: Some(olga), ..Default::default() };
        assert_eq!(store.audit_list(&hers, 50).unwrap().len(), 2);
        let logins = Filter { actions: vec!["login".into(), "login_failed".into()], ..Default::default() };
        assert_eq!((store.audit_count(&logins).unwrap(), store.audit_list(&logins, 50).unwrap().len()), (3, 3));
        let word = |query: &str| store.audit_count(&Filter { query: query.into(), ..Default::default() }).unwrap();
        assert_eq!((word("FORNAX"), word("olga"), word("192.0.2"), word("zzz")), (2, 3, 1, 0));
        // A wildcard character in the word is just a character.
        assert_eq!((word("%"), word("_")), (0, 0));

        // "More": entries older than the given one.
        let page = store.audit_list(&Filter::default(), 2).unwrap();
        let next = store.audit_list(&Filter { before: Some(page[1].id), ..Default::default() }, 2).unwrap();
        assert_eq!(next.iter().map(|e| e.action.as_str()).collect::<Vec<_>>(), vec!["login", "access_granted"]);

        // The person was deleted: the entry stayed and reads.
        store.with_conn(|conn| Ok(conn.execute("DELETE FROM users WHERE id = ?1", [olga])?)).unwrap();
        let kept = store.audit_list(&Filter { query: "olga".into(), ..Default::default() }, 50).unwrap();
        assert_eq!(kept.len(), 3);
        assert!(kept.iter().filter(|e| e.actor == "olga").all(|e| e.user_id.is_none()));

        // Long values are cut instead of breaking the entry.
        store.audit_add(None, &"я".repeat(500), "login", &"t".repeat(1000), &"d".repeat(5000), "ip").unwrap();
        let long = &store.audit_list(&Filter::default(), 1).unwrap()[0];
        assert_eq!((long.actor.chars().count(), long.target.len(), long.detail.len()), (80, 200, 500));

        // Old entries are erased by the term.
        assert_eq!(store.forget_old_audit(now() - 60).unwrap(), 0);
        assert_eq!(store.forget_old_audit(now() + 60).unwrap(), 6);
    }

    #[test]
    fn retention_terms_erase_nothing_by_default() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.keep(), Keep { trash_days: 0, junk_days: 0, audit_days: AUDIT_DAYS });
        store.set_keep(Keep { trash_days: 30, junk_days: 7, audit_days: 90 }).unwrap();
        assert_eq!(store.keep(), Keep { trash_days: 30, junk_days: 7, audit_days: 90 });
        // Negative and excessive values are brought within bounds.
        store.set_keep(Keep { trash_days: -5, junk_days: 100_000, audit_days: 0 }).unwrap();
        assert_eq!(store.keep(), Keep { trash_days: 0, junk_days: 3650, audit_days: 0 });
        // Garbage in the setting is like no setting.
        store.with_conn(|conn| Ok(conn.execute("UPDATE settings SET value = 'lots' WHERE key = 'keep_junk_days'", [])?)).unwrap();
        assert_eq!(store.keep().junk_days, 0);
    }
}
