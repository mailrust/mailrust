// SPDX-License-Identifier: AGPL-3.0-only
//! Your own link domain: what is saved and how the check ended.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// After how many failures in a row a working address switches itself off.
pub const FAILS_TO_DROP: i64 = 3;

/// The sender domain's own link address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkDomain {
    /// The sender domain: `acme.com`.
    pub domain: String,
    /// The name links go through: `link.acme.com`.
    pub host: String,
    /// `pending`, `ok` or `failed`.
    pub state: String,
    /// Why the last check failed, as a word key; empty if it passed.
    pub error: String,
    pub checked_at: Option<i64>,
    pub fails: i64,
}

impl LinkDomain {
    /// Whether the address goes into emails.
    pub fn works(&self) -> bool {
        self.state == "ok"
    }

    /// How many seconds after the previous check it is time to check again.
    /// A working address once a day; one that stumbled after a quarter of an hour:
    /// the next emails depend on it. A broken one once an
    /// hour: when the name is fixed, the address returns to emails by itself.
    pub fn recheck_after(&self) -> i64 {
        match (self.state.as_str(), self.fails) {
            ("ok", 0) => 24 * 3600,
            ("ok", _) => 15 * 60,
            _ => 3600,
        }
    }
}

const ROW: &str = "domain, host, state, error, checked_at, fails";

fn read(row: &rusqlite::Row) -> rusqlite::Result<LinkDomain> {
    Ok(LinkDomain {
        domain: row.get(0)?,
        host: row.get(1)?,
        state: row.get(2)?,
        error: row.get(3)?,
        checked_at: row.get(4)?,
        fails: row.get(5)?,
    })
}

impl Store {
    /// The domain's own link address, whatever state it is in.
    pub fn link_domain(&self, domain: &str) -> Result<Option<LinkDomain>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(&format!("SELECT {ROW} FROM link_domains WHERE domain = ?1"), params![domain.trim().to_lowercase()], read)
                .optional()?)
        })
    }

    /// All saved link addresses, by domain.
    pub fn link_domains(&self) -> Result<Vec<LinkDomain>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {ROW} FROM link_domains ORDER BY domain"))?;
            let rows = stmt.query_map([], read)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Names saved as link addresses: by them a request learns that it
    /// did not come to the installation's address.
    pub fn link_hosts(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT DISTINCT lower(host) FROM link_domains")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Saves a domain's link address. The check follows separately: until
    /// it passes, the address does not go into emails. The same address saved again
    /// does not lose the outcome of the earlier check.
    pub fn set_link_domain(&self, domain: &str, host: &str, user_id: i64) -> Result<()> {
        let (domain, host) = (domain.trim().to_lowercase(), host.trim().to_lowercase());
        anyhow::ensure!(!domain.is_empty() && !host.is_empty(), "the link address has no domain or name");
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO link_domains (domain, host, state, set_by, created_at) VALUES (?1, ?2, 'pending', ?3, ?4)
                 ON CONFLICT (domain) DO UPDATE SET
                     state      = CASE WHEN host = excluded.host THEN state ELSE 'pending' END,
                     error      = CASE WHEN host = excluded.host THEN error ELSE '' END,
                     fails      = CASE WHEN host = excluded.host THEN fails ELSE 0 END,
                     checked_at = CASE WHEN host = excluded.host THEN checked_at ELSE NULL END,
                     set_by     = excluded.set_by,
                     host       = excluded.host",
                params![domain, host, user_id, now()],
            )?;
            Ok(())
        })
    }

    /// Removes a domain's link address. Returns what was removed.
    pub fn drop_link_domain(&self, domain: &str) -> Result<Option<LinkDomain>> {
        let found = self.link_domain(domain)?;
        if found.is_some() {
            self.with_conn(|conn| Ok(conn.execute("DELETE FROM link_domains WHERE domain = ?1", params![domain.trim().to_lowercase()])?))?;
        }
        Ok(found)
    }

    /// Records a check's outcome. `error` is a word key, empty means it passed.
    ///
    /// `strict` means a person checked with the button: what they saw is what is recorded.
    /// A background check forgives a working address two failures in a row: the network
    /// blinks more often than names break.
    pub fn note_link_check(&self, domain: &str, error: &str, strict: bool) -> Result<Option<LinkDomain>> {
        let domain = domain.trim().to_lowercase();
        self.with_conn(|conn| {
            if error.is_empty() {
                conn.execute(
                    "UPDATE link_domains SET state = 'ok', error = '', fails = 0, checked_at = ?2 WHERE domain = ?1",
                    params![domain, now()],
                )?;
            } else {
                conn.execute(
                    "UPDATE link_domains SET
                         state = CASE WHEN state = 'ok' AND NOT ?4 AND fails + 1 < ?5 THEN 'ok' ELSE 'failed' END,
                         error = ?2, fails = fails + 1, checked_at = ?3
                     WHERE domain = ?1",
                    params![domain, error, now(), strict, FAILS_TO_DROP],
                )?;
            }
            Ok(())
        })?;
        self.link_domain(&domain)
    }

    /// The address links of the domain's emails go through, if it is connected
    /// and checked.
    pub fn link_base(&self, domain: &str) -> Option<String> {
        self.link_domain(domain).ok().flatten().filter(LinkDomain::works).map(|link| format!("https://{}", link.host))
    }

    /// The link address due for a recheck: the one that has waited longest.
    pub fn stale_link_domain(&self) -> Result<Option<LinkDomain>> {
        let now = now();
        Ok(self
            .link_domains()?
            .into_iter()
            .filter(|link| link.checked_at.is_none_or(|at| now - at >= link.recheck_after()))
            .min_by_key(|link| link.checked_at.unwrap_or(0)))
    }

    /// This installation's mark: by it the link address check learns that
    /// the name led to this very client. Not a secret: anyone who asks
    /// sees it; created when first needed.
    pub fn instance_id(&self) -> Result<String> {
        if let Some(id) = self.global_setting("instance_id")?.filter(|id| id.len() == 32) {
            return Ok(id);
        }
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("could not get random bytes: {e}"))?;
        let id = hex::encode(raw);
        self.set_global_setting("instance_id", Some(&id))?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    fn stand() -> (Store, i64) {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        (store, derek)
    }

    #[test]
    fn the_address_goes_into_emails_only_after_the_check() {
        let (store, derek) = stand();
        assert_eq!(store.link_base("fornax.test"), None);

        store.set_link_domain(" Fornax.TEST ", "Link.Fornax.test", derek).unwrap();
        let link = store.link_domain("fornax.test").unwrap().unwrap();
        assert_eq!((link.host.as_str(), link.state.as_str(), link.works()), ("link.fornax.test", "pending", false));
        assert_eq!(store.link_base("fornax.test"), None, "an unchecked address does not go into emails");
        assert_eq!(store.link_hosts().unwrap(), vec!["link.fornax.test"]);

        let link = store.note_link_check("fornax.test", "", true).unwrap().unwrap();
        assert!(link.works() && link.checked_at.is_some());
        assert_eq!(store.link_base("FORNAX.test").as_deref(), Some("https://link.fornax.test"));
        assert_eq!(store.link_base("oilco.test"), None, "another domain does not get the address");

        // The same address saved again keeps its check; a different one loses it.
        store.set_link_domain("fornax.test", "link.fornax.test", derek).unwrap();
        assert!(store.link_domain("fornax.test").unwrap().unwrap().works());
        store.set_link_domain("fornax.test", "go.fornax.test", derek).unwrap();
        let link = store.link_domain("fornax.test").unwrap().unwrap();
        assert_eq!((link.host.as_str(), link.state.as_str(), link.checked_at), ("go.fornax.test", "pending", None));
        assert_eq!(store.link_domains().unwrap().len(), 1);

        let gone = store.drop_link_domain("fornax.test").unwrap().unwrap();
        assert_eq!(gone.host, "go.fornax.test");
        assert!(store.drop_link_domain("fornax.test").unwrap().is_none() && store.link_hosts().unwrap().is_empty());
    }

    #[test]
    fn a_background_check_forgives_two_failures_and_the_button_none() {
        let (store, derek) = stand();
        store.set_link_domain("fornax.test", "link.fornax.test", derek).unwrap();
        store.note_link_check("fornax.test", "", false).unwrap();

        // The network blinked twice: the address is still in emails but checked more often.
        for fails in 1..FAILS_TO_DROP {
            let link = store.note_link_check("fornax.test", "link_fail_connect", false).unwrap().unwrap();
            assert_eq!((link.state.as_str(), link.fails, link.error.as_str()), ("ok", fails, "link_fail_connect"));
            assert_eq!(link.recheck_after(), 15 * 60);
        }
        // The third in a row: switched off.
        let link = store.note_link_check("fornax.test", "link_fail_connect", false).unwrap().unwrap();
        assert_eq!((link.state.as_str(), link.fails), ("failed", FAILS_TO_DROP));
        assert_eq!((store.link_base("fornax.test"), link.recheck_after()), (None, 3600));

        // Fixed: it came back by itself, the failure count is reset.
        let link = store.note_link_check("fornax.test", "", false).unwrap().unwrap();
        assert_eq!((link.state.as_str(), link.fails, link.error.as_str(), link.recheck_after()), ("ok", 0, "", 24 * 3600));

        // A button check says it as it is: failed means switched off at once.
        let link = store.note_link_check("fornax.test", "link_fail_other", true).unwrap().unwrap();
        assert_eq!((link.state.as_str(), link.fails), ("failed", 1));
        // A check does not create an address that does not exist.
        assert!(store.note_link_check("nobody.test", "", true).unwrap().is_none());
    }

    #[test]
    fn the_one_waiting_longest_is_rechecked() {
        let (store, derek) = stand();
        assert!(store.stale_link_domain().unwrap().is_none());
        store.set_link_domain("a.test", "link.a.test", derek).unwrap();
        store.set_link_domain("b.test", "link.b.test", derek).unwrap();
        // Never checked ones first.
        store.note_link_check("a.test", "", false).unwrap();
        assert_eq!(store.stale_link_domain().unwrap().unwrap().domain, "b.test");
        store.note_link_check("b.test", "", false).unwrap();
        assert!(store.stale_link_domain().unwrap().is_none(), "freshly checked ones wait a day");

        // A working one after a day, one that stumbled after a quarter of an hour.
        let age = |domain: &str, seconds: i64| {
            store.with_conn(|conn| Ok(conn.execute("UPDATE link_domains SET checked_at = checked_at - ?2 WHERE domain = ?1", params![domain, seconds])?)).unwrap();
        };
        age("a.test", 23 * 3600);
        assert!(store.stale_link_domain().unwrap().is_none());
        age("a.test", 2 * 3600);
        assert_eq!(store.stale_link_domain().unwrap().unwrap().domain, "a.test");
        store.note_link_check("a.test", "link_fail_connect", false).unwrap();
        assert!(store.stale_link_domain().unwrap().is_none());
        age("a.test", 16 * 60);
        assert_eq!(store.stale_link_domain().unwrap().unwrap().domain, "a.test");

        // The person was deleted: the link address stays: it belongs to the domain, not the person.
        store.delete_user(derek).unwrap();
        assert_eq!(store.link_domains().unwrap().len(), 2);
    }

    #[test]
    fn the_installation_mark_is_created_once_and_never_changes() {
        let (store, _) = stand();
        let first = store.instance_id().unwrap();
        assert!(first.len() == 32 && first.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(store.instance_id().unwrap(), first);
        assert_ne!(Store::open_in_memory().unwrap().instance_id().unwrap(), first);
    }
}
