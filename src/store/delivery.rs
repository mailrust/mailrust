// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Deliverability: domain health, DMARC reports, delivery tests.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::Store;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// What DMARC reports say about a domain over a period.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DmarcSummary {
    /// Emails on behalf of the domain, according to the receiving services.
    pub total: i64,
    /// Of these, passed the check.
    pub passed: i64,
    /// Addresses that sent emails that failed it: the address, how many
    /// emails, what was done with them. The noisiest first.
    pub failing: Vec<(String, i64, String)>,
    /// Who sent reports: the service and how many emails it saw.
    pub orgs: Vec<(String, i64)>,
    /// The end of the freshest report.
    pub last_at: Option<i64>,
}

/// A delivery test as it is seen on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub id: i64,
    pub from_account: i64,
    pub to_account: i64,
    pub from_email: String,
    pub to_email: String,
    pub message_id: String,
    pub sent_at: i64,
    pub verdict: String,
    pub spf: String,
    pub dkim: String,
    pub dmarc: String,
}

const PROBE: &str = "p.id, p.from_account, p.to_account, f.email, t.email, p.message_id, p.sent_at,
    p.verdict, p.spf, p.dkim, p.dmarc";

impl Store {
    // ── Shared settings ─────────────────────────────────────────────────

    /// A setting for the whole installation, not for a person.
    pub fn global_setting(&self, key: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT value FROM settings WHERE user_id IS NULL AND key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub fn set_global_setting(&self, key: &str, value: Option<&str>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM settings WHERE user_id IS NULL AND key = ?1", params![key])?;
            if let Some(value) = value {
                conn.execute(
                    "INSERT INTO settings (user_id, key, value) VALUES (NULL, ?1, ?2)",
                    params![key, value],
                )?;
            }
            Ok(())
        })
    }

    // ── Domain health ─────────────────────────────────────────────────

    /// What is known about the domain and when it was learned.
    pub fn domain_health(&self, domain: &str) -> Result<Option<(String, i64)>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT data, checked_at FROM domain_health WHERE domain = ?1",
                    params![domain.trim()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
    }

    pub fn save_domain_health(&self, domain: &str, data: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO domain_health (domain, data, checked_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (domain) DO UPDATE SET data = ?2, checked_at = ?3",
                params![domain.trim().to_lowercase(), data, now()],
            )?;
            Ok(())
        })
    }

    /// Whom to tell about trouble with a domain: everyone who has a mailbox on it open, and
    /// in which language: the language of the person's last campaign, and if there were none,
    /// the default. Background work has no interface language.
    pub fn people_of_domain(&self, domain: &str) -> Result<Vec<(i64, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT x.user_id,
                        coalesce((SELECT c.lang FROM campaigns c WHERE c.user_id = x.user_id
                                  ORDER BY c.id DESC LIMIT 1), ?2)
                 FROM account_access x
                 JOIN accounts a ON a.id = x.account_id
                 WHERE a.email LIKE '%@' || ?1",
            )?;
            let rows = stmt.query_map(params![domain.trim(), crate::i18n::FALLBACK], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // ── DMARC reports ────────────────────────────────────────────────────

    /// Stores a report's rows. Returns how many of them are new: the same
    /// report sent a second time adds nothing.
    pub fn add_dmarc_rows(&self, account_id: i64, report: &crate::dmarc::Report) -> Result<usize> {
        self.with_conn(|conn| {
            let mut added = 0usize;
            for row in &report.rows {
                added += conn.execute(
                    "INSERT INTO dmarc_rows (account_id, domain, org, report_id, begin_at, end_at, source_ip,
                                             count, disposition, dkim, spf, header_from)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                     ON CONFLICT DO NOTHING",
                    params![
                        account_id,
                        report.domain,
                        report.org,
                        report.report_id,
                        report.begin,
                        report.end,
                        row.source_ip,
                        row.count,
                        row.disposition,
                        row.dkim,
                        row.spf,
                        row.header_from,
                    ],
                )?;
            }
            Ok(added)
        })
    }

    /// A summary of reports about a domain, from those that came to mailboxes open
    /// to the person: other people's reports, even about the same domain, are not shown to them.
    pub fn dmarc_summary(&self, user_id: i64, domain: &str, since: i64) -> Result<DmarcSummary> {
        let own = "account_id IN (SELECT account_id FROM account_access WHERE user_id = ?1)
                   AND domain = ?2 AND end_at >= ?3";
        self.with_conn(|conn| {
            let mut summary = DmarcSummary::default();

            let (total, passed, last_at): (i64, i64, Option<i64>) = conn.query_row(
                &format!(
                    "SELECT coalesce(sum(count), 0),
                            coalesce(sum(CASE WHEN dkim = 'pass' OR spf = 'pass' THEN count ELSE 0 END), 0),
                            max(end_at)
                     FROM dmarc_rows WHERE {own}"
                ),
                params![user_id, domain, since],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            summary.total = total;
            summary.passed = passed;
            summary.last_at = last_at;

            let mut stmt = conn.prepare(&format!(
                "SELECT source_ip, sum(count), max(disposition) FROM dmarc_rows
                 WHERE {own} AND dkim != 'pass' AND spf != 'pass'
                 GROUP BY source_ip ORDER BY 2 DESC, 1 LIMIT 8"
            ))?;
            summary.failing = stmt
                .query_map(params![user_id, domain, since], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;

            let mut stmt = conn.prepare(&format!(
                "SELECT org, sum(count) FROM dmarc_rows WHERE {own} GROUP BY org ORDER BY 2 DESC, 1 LIMIT 8"
            ))?;
            summary.orgs = stmt
                .query_map(params![user_id, domain, since], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;

            Ok(summary)
        })
    }

    // ── Delivery tests ───────────────────────────────────────────────

    pub fn start_probe(&self, user_id: i64, from_account: i64, to_account: i64, message_id: &str) -> Result<i64> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO delivery_probes (user_id, from_account, to_account, message_id, sent_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![user_id, from_account, to_account, message_id, now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Tests still waiting for their email.
    pub fn open_probes(&self, limit: i64) -> Result<Vec<Probe>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROBE} FROM delivery_probes p
                 JOIN accounts f ON f.id = p.from_account
                 JOIN accounts t ON t.id = p.to_account
                 WHERE p.verdict = '' ORDER BY p.sent_at LIMIT ?1"
            ))?;
            let rows = stmt.query_map(params![limit], row_to_probe)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The person's latest tests, newest first.
    pub fn probes_of(&self, user_id: i64, limit: i64) -> Result<Vec<Probe>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROBE} FROM delivery_probes p
                 JOIN accounts f ON f.id = p.from_account
                 JOIN accounts t ON t.id = p.to_account
                 WHERE p.user_id = ?1 ORDER BY p.sent_at DESC, p.id DESC LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![user_id, limit], row_to_probe)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn settle_probe(&self, id: i64, verdict: &str, spf: &str, dkim: &str, dmarc: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE delivery_probes SET verdict = ?1, spf = ?2, dkim = ?3, dmarc = ?4, settled_at = ?5
                 WHERE id = ?6 AND verdict = ''",
                params![verdict, spf, dkim, dmarc, now(), id],
            )?;
            Ok(())
        })
    }

    /// Where the email with this number landed in this mailbox: the folder's role and how
    /// the recipient's server judged its authenticity. A copy in Sent
    /// and a draft do not count as "arrived".
    pub fn where_landed(&self, account_id: i64, message_id: &str) -> Result<Option<(String, String, String, String)>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT coalesce(f.role, ''), coalesce(m.spf_result, ''), coalesce(m.dkim_result, ''),
                            coalesce(m.dmarc_result, '')
                     FROM messages m JOIN folders f ON f.id = m.folder_id
                     WHERE m.account_id = ?1 AND m.message_id = ?2
                       AND coalesce(f.role, '') NOT IN ('sent', 'drafts')
                     ORDER BY m.id DESC LIMIT 1",
                    params![account_id, message_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?)
        })
    }

    /// The person's campaign and newsletter emails from this domain's mailboxes over
    /// a period: how many went out and how many bounced or were not accepted.
    /// A newsletter email not sent because of the suppression list does not count: it
    /// was never sent at all.
    pub fn domain_sends(&self, user_id: i64, domain: &str, since: i64) -> Result<(i64, i64)> {
        self.with_conn(|conn| {
            let (campaigns, campaigns_bad): (i64, i64) = conn.query_row(
                "SELECT count(*), coalesce(sum(s.bounce IN ('hard', 'blocked') OR s.failed IS NOT NULL), 0)
                 FROM campaign_sends s
                 JOIN accounts a ON a.id = s.account_id
                 WHERE s.user_id = ?1 AND s.queued_at >= ?3 AND a.email LIKE '%@' || ?2",
                params![user_id, domain, since],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let (issues, issues_bad): (i64, i64) = conn.query_row(
                "SELECT count(*), coalesce(sum(d.bounce IN ('hard', 'blocked') OR d.failed IS NOT NULL), 0)
                 FROM deliveries d
                 JOIN issues i ON i.id = d.issue_id
                 JOIN lists l ON l.id = i.list_id
                 JOIN accounts a ON a.id = d.account_id
                 WHERE l.user_id = ?1 AND d.queued_at >= ?3 AND a.email LIKE '%@' || ?2
                   AND coalesce(d.failed, '') != 'suppressed'",
                params![user_id, domain, since],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok((campaigns + issues, campaigns_bad + issues_bad))
        })
    }
}

fn row_to_probe(row: &rusqlite::Row<'_>) -> rusqlite::Result<Probe> {
    Ok(Probe {
        id: row.get(0)?,
        from_account: row.get(1)?,
        to_account: row.get(2)?,
        from_email: row.get(3)?,
        to_email: row.get(4)?,
        message_id: row.get(5)?,
        sent_at: row.get(6)?,
        verdict: row.get(7)?,
        spf: row.get(8)?,
        dkim: row.get(9)?,
        dmarc: row.get(10)?,
    })
}
