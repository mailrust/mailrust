// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Issued licenses: the vendor's records (see `schema_065_issued_licenses.sql`).

use anyhow::Result;
use rusqlite::{OptionalExtension, Row, params};

use super::Store;

/// An issued license, as the vendor remembers it.
#[derive(Debug, Clone)]
pub struct Issued {
    pub id: String,
    pub name: String,
    pub email: String,
    pub boxes: u32,
    pub starts: String,
    pub until: String,
    pub key: String,
    pub note: String,
    pub source: String,
    pub renews: String,
    pub created_at: i64,
    pub sent_at: Option<i64>,
}

fn link_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(token.as_bytes()))
}

const COLUMNS: &str = "id, name, email, boxes, starts, until, key, note, source, renews, created_at, sent_at";

fn issued(row: &Row) -> rusqlite::Result<Issued> {
    Ok(Issued {
        id: row.get(0)?,
        name: row.get(1)?,
        email: row.get(2)?,
        boxes: row.get::<_, i64>(3)?.max(0) as u32,
        starts: row.get(4)?,
        until: row.get(5)?,
        key: row.get(6)?,
        note: row.get(7)?,
        source: row.get(8)?,
        renews: row.get(9)?,
        created_at: row.get(10)?,
        sent_at: row.get(11)?,
    })
}

/// What to record about a new license.
pub struct NewIssued<'a> {
    pub license: &'a crate::license::License,
    /// To whom, without the address: the address has its own field.
    pub name: &'a str,
    pub email: &'a str,
    pub key: &'a str,
    pub note: &'a str,
    pub source: &'a str,
    pub order_ref: &'a str,
    pub renews: &'a str,
    pub created_by: Option<i64>,
}

impl Store {
    pub fn record_issued(&self, new: &NewIssued) -> Result<()> {
        let license = new.license;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO issued_licenses (id, name, email, boxes, starts, until, key, note, source, order_ref, renews, created_by, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    license.id,
                    new.name.trim(),
                    new.email.trim(),
                    license.boxes as i64,
                    license.from.to_string(),
                    license.until.to_string(),
                    new.key,
                    new.note.trim(),
                    new.source,
                    new.order_ref,
                    new.renews,
                    new.created_by,
                    chrono::Utc::now().timestamp(),
                ],
            )?;
            Ok(())
        })
    }

    /// Everything issued, newest first.
    pub fn issued_licenses(&self) -> Result<Vec<Issued>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {COLUMNS} FROM issued_licenses ORDER BY created_at DESC, id DESC"))?;
            let rows = stmt.query_map([], issued)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn issued_license(&self, id: &str) -> Result<Option<Issued>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(&format!("SELECT {COLUMNS} FROM issued_licenses WHERE id = ?1"), params![id], issued)
                .optional()?)
        })
    }

    /// A customer's licenses, by the address they bought with.
    pub fn licenses_of(&self, email: &str) -> Result<Vec<Issued>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM issued_licenses WHERE lower(email) = lower(?1) ORDER BY created_at DESC, id DESC"
            ))?;
            let rows = stmt.query_map(params![email.trim()], issued)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// A sign-in link to the account page: the link itself goes out, its fingerprint into the database.
    pub fn create_customer_link(&self, email: &str, seconds: i64) -> Result<String> {
        let mut bytes = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).map_err(|_| anyhow::anyhow!("no randomness"))?;
        let token = hex::encode(bytes);
        let now = chrono::Utc::now().timestamp();
        self.with_conn(|conn| {
            conn.execute("DELETE FROM customer_links WHERE expires_at < ?1", params![now])?;
            conn.execute(
                "INSERT INTO customer_links (token_hash, email, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
                params![link_hash(&token), email.trim(), now, now + seconds],
            )?;
            Ok(())
        })?;
        Ok(token)
    }

    /// Whose sign-in: the address, if the link still works.
    pub fn customer_of(&self, token: &str) -> Result<Option<String>> {
        if token.len() != 64 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(None);
        }
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT email FROM customer_links WHERE token_hash = ?1 AND expires_at > ?2",
                    params![link_hash(token), chrono::Utc::now().timestamp()],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Sign out: the link no longer lets anyone in.
    pub fn forget_customer_link(&self, token: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM customer_links WHERE token_hash = ?1", params![link_hash(token)])?;
            Ok(())
        })
    }

    /// A license paid through Polar. `false`: this order already has its license
    /// (Polar repeats a webhook until it hears 2xx).
    pub fn record_polar(&self, new: &NewIssued, order: &str, subscription: &str, customer: &str) -> Result<bool> {
        let license = new.license;
        self.with_conn(|conn| {
            let known: i64 = conn.query_row("SELECT count(*) FROM issued_licenses WHERE polar_order = ?1", params![order], |row| row.get(0))?;
            if known > 0 {
                return Ok(false);
            }
            conn.execute(
                "INSERT INTO issued_licenses (id, name, email, boxes, starts, until, key, note, source, order_ref, renews, created_by, created_at,
                                              polar_order, polar_subscription, polar_customer)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'polar', ?9, ?10, NULL, ?11, ?9, ?12, ?13)",
                params![
                    license.id,
                    new.name.trim(),
                    new.email.trim(),
                    license.boxes as i64,
                    license.from.to_string(),
                    license.until.to_string(),
                    new.key,
                    new.note.trim(),
                    order,
                    new.renews,
                    chrono::Utc::now().timestamp(),
                    subscription,
                    customer,
                ],
            )?;
            Ok(true)
        })
    }

    /// The latest license of a Polar subscription: a renewal continues from it.
    pub fn last_of_subscription(&self, subscription: &str) -> Result<Option<Issued>> {
        if subscription.is_empty() {
            return Ok(None);
        }
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {COLUMNS} FROM issued_licenses WHERE polar_subscription = ?1 ORDER BY until DESC, created_at DESC LIMIT 1"),
                    params![subscription],
                    issued,
                )
                .optional()?)
        })
    }

    /// The license that continues this one: the same paid subscription, ending later.
    /// What a customer's installation fetches by itself when its key runs out.
    pub fn next_license(&self, id: &str) -> Result<Option<Issued>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {COLUMNS} FROM issued_licenses n WHERE n.polar_subscription != ''
                           AND n.polar_subscription = (SELECT polar_subscription FROM issued_licenses WHERE id = ?1)
                           AND n.until > (SELECT until FROM issued_licenses WHERE id = ?1)
                         ORDER BY n.until DESC LIMIT 1"
                    ),
                    params![id],
                    issued,
                )
                .optional()?)
        })
    }

    /// The customer's number in Polar, by the address they bought with: it opens Polar's portal.
    pub fn polar_customer_of(&self, email: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT polar_customer FROM issued_licenses WHERE lower(email) = lower(?1) AND polar_customer != ''
                     ORDER BY created_at DESC LIMIT 1",
                    params![email.trim()],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// The key went to the customer by email.
    pub fn mark_license_sent(&self, id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE issued_licenses SET sent_at = ?2 WHERE id = ?1", params![id, chrono::Utc::now().timestamp()])?;
            Ok(())
        })
    }

    /// The Polar subscription and customer a license was paid by; empty for others.
    pub fn polar_of(&self, id: &str) -> Result<Option<(String, String)>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT polar_subscription, polar_customer FROM issued_licenses WHERE id = ?1 AND polar_subscription != ''",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
    }

    /// What a metered subscription already sent to Polar in its current period.
    pub fn metered(&self, subscription: &str) -> Result<Option<Metered>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT subscription, customer, period_start, period_end, sent, reported, reported_at FROM polar_metered WHERE subscription = ?1",
                    params![subscription],
                    |row| {
                        Ok(Metered {
                            subscription: row.get(0)?,
                            customer: row.get(1)?,
                            period_start: row.get(2)?,
                            period_end: row.get(3)?,
                            sent: row.get(4)?,
                            reported: row.get(5)?,
                            reported_at: row.get(6)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// The subscription's current period, as Polar says. A new period starts from zero:
    /// its bill is its own peak.
    pub fn set_metered_period(&self, subscription: &str, customer: &str, start: &str, end: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO polar_metered (subscription, customer, period_start, period_end) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (subscription) DO UPDATE SET
                   customer = excluded.customer,
                   sent = CASE WHEN polar_metered.period_start = excluded.period_start THEN polar_metered.sent ELSE 0 END,
                   period_start = excluded.period_start,
                   period_end = excluded.period_end",
                params![subscription, customer, start, end],
            )?;
            Ok(())
        })
    }

    /// The installation reported how many mailboxes its license counts now.
    pub fn note_metered_report(&self, subscription: &str, mailboxes: i64, at: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE polar_metered SET reported = ?2, reported_at = ?3 WHERE subscription = ?1",
                params![subscription, mailboxes, at],
            )?;
            Ok(())
        })
    }

    /// Polar now has this many mailboxes for the period.
    pub fn set_metered_sent(&self, subscription: &str, period_start: &str, sent: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE polar_metered SET sent = max(sent, ?3) WHERE subscription = ?1 AND period_start = ?2",
                params![subscription, period_start, sent],
            )?;
            Ok(())
        })
    }
}

/// A metered subscription on the seller's side; see `schema_070_hosting.sql`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metered {
    pub subscription: String,
    pub customer: String,
    pub period_start: String,
    /// When the period ends (seconds); after it Polar is asked for the new one.
    pub period_end: i64,
    pub sent: i64,
    pub reported: i64,
    pub reported_at: Option<i64>,
}

/// How many mailboxes to add to the period's meter for a report: what the peak grew by.
/// The meter sums what we send, so the period's bill is its highest report.
pub fn metered_growth(sent: i64, reported: i64) -> Option<i64> {
    (reported > sent).then(|| reported - sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_higher_peak_goes_to_the_meter() {
        assert_eq!(metered_growth(0, 12), Some(12));
        assert_eq!(metered_growth(12, 15), Some(3));
        assert_eq!(metered_growth(15, 15), None);
        assert_eq!(metered_growth(15, 9), None);
        assert_eq!(metered_growth(0, 0), None);
    }

    #[test]
    fn a_new_period_starts_from_zero_and_the_same_keeps_what_was_sent() {
        let store = Store::open_in_memory().unwrap();
        store.set_metered_period("sub_1", "cus_1", "2026-12-01", 100).unwrap();
        store.set_metered_sent("sub_1", "2026-12-01", 40).unwrap();
        store.set_metered_sent("sub_1", "2026-12-01", 30).unwrap();
        assert_eq!(store.metered("sub_1").unwrap().unwrap().sent, 40, "sent never goes down");
        store.set_metered_period("sub_1", "cus_1", "2026-12-01", 100).unwrap();
        assert_eq!(store.metered("sub_1").unwrap().unwrap().sent, 40, "the same period keeps it");
        store.set_metered_sent("sub_1", "2026-11-01", 90).unwrap();
        assert_eq!(store.metered("sub_1").unwrap().unwrap().sent, 40, "a stale period does not write");
        store.set_metered_period("sub_1", "cus_1", "2027-01-01", 200).unwrap();
        let row = store.metered("sub_1").unwrap().unwrap();
        assert_eq!((row.sent, row.period_start.as_str(), row.period_end), (0, "2027-01-01", 200));
        store.note_metered_report("sub_1", 7, 150).unwrap();
        let row = store.metered("sub_1").unwrap().unwrap();
        assert_eq!((row.reported, row.reported_at), (7, Some(150)));
        assert!(store.metered("sub_2").unwrap().is_none());
    }
}
