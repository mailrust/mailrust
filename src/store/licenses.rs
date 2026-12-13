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
}
