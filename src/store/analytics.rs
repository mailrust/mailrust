// SPDX-License-Identifier: AGPL-3.0-only
//! Analytics: what the database knows about mail over a period of time.
//!
//! Only queries here. Each answers one question and counts it for
//! one person: by the mailboxes open to them, by their campaigns, their
//! lists, their site keys. Nothing foreign gets into these numbers with any
//! filter: the per-person filter stands in the query itself, not in the handler.
//!
//! Time is laid out over the person's local days: their zone offset is passed
//! together with the period (`Span::shift`). Spreading days into chart columns,
//! shares and comparisons is done by `crate::analytics`.
//!
//! All queries go over the database's second connection (`Store::with_reader`): a year's
//! report over a big mailbox takes long to compute, and the main connection must stay
//! free for mail during that time.

use anyhow::Result;
use rusqlite::params;

use super::Store;

/// A period `[from, to)` and the person's zone offset in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub from: i64,
    pub to: i64,
    pub shift: i64,
}

impl Span {
    /// A period of the same length right before this one: it is compared with.
    pub fn before(&self) -> Span {
        Span { from: self.from - (self.to - self.from), to: self.from, shift: self.shift }
    }
}

/// A count by local days: day number → how many.
pub type ByDay = Vec<(i64, i64)>;

/// The emails of the mailboxes open to the person (`?1`).
///
/// We go by an index that holds everything the count needs: mailbox, time,
/// folder, email kind, sender, conversation (`schema_053_stats.sql`). The query
/// does not look into the email table itself: on a big mailbox over a year that is
/// a hundred thousand disk accesses that do not happen. The index is named explicitly: without
/// a hint the database chose another one every other time, by folder, and went to the table.
const MAIL: &str = "FROM messages m INDEXED BY idx_messages_stats
    WHERE m.account_id IN (SELECT account_id FROM account_access WHERE user_id = ?1)";

/// Arrived: everything except one's own sent, drafts, trash and spam.
const CAME: &str = "m.folder_id IN (SELECT f.id FROM folders f WHERE coalesce(f.role, '') NOT IN ('sent', 'drafts', 'trash', 'junk'))";

/// One's own emails to people: "Sent" without what the client sent itself:
/// campaigns, mailing issues, site emails and delivery checks. Their own
/// sections count them; here they would produce a hundred "written" emails a
/// day for a person who wrote none.
const WROTE: &str = "m.folder_id IN (SELECT f.id FROM folders f WHERE f.role = 'sent')
    AND NOT EXISTS (SELECT 1 FROM campaign_sends x WHERE x.message_id = m.message_id)
    AND NOT EXISTS (SELECT 1 FROM deliveries x WHERE x.message_id = m.message_id)
    AND NOT EXISTS (SELECT 1 FROM api_sends x WHERE x.message_id = m.message_id)
    AND NOT EXISTS (SELECT 1 FROM delivery_probes x WHERE x.message_id = m.message_id)";

/// Not from oneself: correspondence between one's own mailboxes is not "arrived".
/// Addresses are compared regardless of Latin case, the way
/// mail itself compares them.
const NOT_OWN: &str = "m.from_addr COLLATE NOCASE NOT IN (
    SELECT a.email FROM accounts a JOIN account_access x ON x.account_id = a.id AND x.user_id = ?1)";

/// How many rows we take into "per email" breakdowns: one person never has more
/// in a period, and the limit keeps one query from eating memory.
const ROWS_MAX: i64 = 200_000;

// ── Mail ────────────────────────────────────────────────────────────────

/// How much arrived and left.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailCounts {
    pub came: i64,
    /// Of what arrived: from people, newsletters and notifications.
    pub people: i64,
    pub news: i64,
    pub auto: i64,
    /// Written by the person themselves.
    pub sent: i64,
}

/// Who writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    pub address: String,
    pub name: String,
    pub count: i64,
}

/// One mailbox's flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxFlow {
    pub account_id: i64,
    pub email: String,
    pub came: i64,
    pub sent: i64,
}

/// How emails from people were answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Waits {
    /// How many seconds an email waited for a reply, for each answered one.
    pub answered: Vec<i64>,
    /// How many emails from people were left without a reply.
    pub unanswered: i64,
}

fn by_day(conn: &rusqlite::Connection, sql: &str, user_id: i64, span: Span) -> rusqlite::Result<ByDay> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![user_id, span.from, span.to, span.shift], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

impl Store {
    /// How many emails arrived and how many the person wrote themselves.
    pub fn mail_counts(&self, user_id: i64, span: Span) -> Result<MailCounts> {
        self.with_reader(|conn| {
            let (came, people, news, auto): (i64, Option<i64>, Option<i64>, Option<i64>) = conn.query_row(
                &format!(
                    "SELECT count(*), sum(m.kind = 'people'), sum(m.kind = 'news'), sum(m.kind = 'auto')
                     {MAIL} AND {CAME} AND {NOT_OWN} AND m.received_at >= ?2 AND m.received_at < ?3"
                ),
                params![user_id, span.from, span.to],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            let sent: i64 = conn.query_row(
                &format!("SELECT count(*) {MAIL} AND {WROTE} AND m.received_at >= ?2 AND m.received_at < ?3"),
                params![user_id, span.from, span.to],
                |row| row.get(0),
            )?;
            Ok(MailCounts { came, people: people.unwrap_or(0), news: news.unwrap_or(0), auto: auto.unwrap_or(0), sent })
        })
    }

    /// The flow by day: arrived and written.
    pub fn mail_flow(&self, user_id: i64, span: Span) -> Result<(ByDay, ByDay)> {
        self.with_reader(|conn| {
            let came = by_day(
                conn,
                &format!(
                    "SELECT (m.received_at + ?4) / 86400, count(*) {MAIL}
                     AND {CAME} AND {NOT_OWN} AND m.received_at >= ?2 AND m.received_at < ?3 GROUP BY 1"
                ),
                user_id,
                span,
            )?;
            let sent = by_day(
                conn,
                &format!("SELECT (m.received_at + ?4) / 86400, count(*) {MAIL} AND {WROTE} AND m.received_at >= ?2 AND m.received_at < ?3 GROUP BY 1"),
                user_id,
                span,
            )?;
            Ok((came, sent))
        })
    }

    /// Which people write most often.
    pub fn mail_senders(&self, user_id: i64, span: Span, limit: i64) -> Result<Vec<Sender>> {
        self.with_reader(|conn| {
            // The count goes by the index; the name is not in it, and we go to
            // the table for it only for the few who got into the list.
            // The name is from the last email where it is given: an address is
            // written both capitalised and not, and not signed in every email.
            let mut stmt = conn.prepare(&format!(
                "SELECT top.address,
                        coalesce((SELECT x.from_name FROM messages x
                                  WHERE x.from_addr IN (top.address, top.other) AND x.from_name != ''
                                    AND x.account_id IN (SELECT account_id FROM account_access WHERE user_id = ?1)
                                  ORDER BY x.received_at DESC LIMIT 1), ''),
                        top.letters
                 FROM (SELECT min(m.from_addr) AS address, max(m.from_addr) AS other, count(*) AS letters {MAIL}
                       AND {CAME} AND {NOT_OWN} AND m.kind = 'people' AND m.from_addr != ''
                       AND m.received_at >= ?2 AND m.received_at < ?3
                       GROUP BY m.from_addr COLLATE NOCASE ORDER BY 3 DESC, 1 LIMIT ?4) AS top
                 ORDER BY top.letters DESC, top.address"
            ))?;
            let rows = stmt.query_map(params![user_id, span.from, span.to, limit], |row| {
                Ok(Sender { address: row.get::<_, String>(0)?.to_lowercase(), name: row.get(1)?, count: row.get(2)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The flow by mailbox, in the order the person's mailboxes stand.
    pub fn mail_boxes(&self, user_id: i64, span: Span) -> Result<Vec<BoxFlow>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT a.id, a.email,
                        (SELECT count(*) FROM messages m INDEXED BY idx_messages_stats
                         WHERE m.account_id = a.id AND {CAME} AND {NOT_OWN} AND m.received_at >= ?2 AND m.received_at < ?3),
                        (SELECT count(*) FROM messages m INDEXED BY idx_messages_stats
                         WHERE m.account_id = a.id AND {WROTE} AND m.received_at >= ?2 AND m.received_at < ?3)
                 FROM accounts a JOIN account_access acc ON acc.account_id = a.id AND acc.user_id = ?1
                 ORDER BY a.sort_order, a.id"
            ))?;
            let rows = stmt.query_map(params![user_id, span.from, span.to], |row| {
                Ok(BoxFlow { account_id: row.get(0)?, email: row.get(1)?, came: row.get(2)?, sent: row.get(3)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// At which hours of the day people write: twenty-four numbers, in the person's
    /// local time.
    pub fn mail_hours(&self, user_id: i64, span: Span) -> Result<[i64; 24]> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT ((m.received_at + ?4) % 86400) / 3600, count(*) {MAIL}
                 AND {CAME} AND {NOT_OWN} AND m.kind = 'people' AND m.received_at >= ?2 AND m.received_at < ?3 GROUP BY 1"
            ))?;
            let mut out = [0i64; 24];
            for row in stmt.query_map(params![user_id, span.from, span.to, span.shift], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))? {
                let (hour, count) = row?;
                if let Some(slot) = out.get_mut(hour.rem_euclid(24) as usize) {
                    *slot += count;
                }
            }
            Ok(out)
        })
    }

    /// How long emails from people waited for a reply. A reply is one's own email in the same
    /// conversation that left later; the same sign by which "Today"
    /// decides that an email is still waiting.
    pub fn mail_waits(&self, user_id: i64, span: Span) -> Result<Waits> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT (SELECT min(s.received_at) FROM messages s
                         WHERE s.thread_id = m.thread_id AND s.received_at > m.received_at
                           AND s.folder_id IN (SELECT f.id FROM folders f WHERE f.role = 'sent')) - m.received_at
                 {MAIL}
                 AND {CAME} AND {NOT_OWN} AND m.kind = 'people' AND m.thread_id IS NOT NULL
                   AND m.received_at >= ?2 AND m.received_at < ?3
                 ORDER BY m.received_at DESC LIMIT ?4"
            ))?;
            let mut out = Waits::default();
            for wait in stmt.query_map(params![user_id, span.from, span.to, ROWS_MAX], |row| row.get::<_, Option<i64>>(0))? {
                match wait? {
                    Some(seconds) => out.answered.push(seconds),
                    None => out.unanswered += 1,
                }
            }
            Ok(out)
        })
    }
}

// ── Team ────────────────────────────────────────────────────────────────

/// The person's shared mailboxes (`?1`): those they and at least one other person have access to. Team
/// numbers are counted only over them, and are visible to everyone with access to the mailbox:
/// shared work is shared after all.
const SHARED: &str = "SELECT a.account_id FROM account_access a
    WHERE a.user_id = ?1 AND (SELECT count(*) FROM account_access x WHERE x.account_id = a.account_id) > 1";

/// A team member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: i64,
    pub name: String,
}

/// A request (a person's email to a shared mailbox) and what became of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub account_id: i64,
    pub at: i64,
    /// After how many seconds the first reply left the mailbox. Empty means it did not.
    pub wait: Option<i64>,
    /// Who replied. Zero means the client does not know: the reply was sent by another
    /// program, or the person has been removed since.
    pub by: i64,
}

impl Store {
    /// The person's shared mailboxes, in the order they stand for them.
    pub fn team_boxes(&self, user_id: i64) -> Result<Vec<(i64, String)>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT a.id, a.email FROM accounts a WHERE a.id IN ({SHARED}) ORDER BY a.sort_order, a.id"))?;
            let rows = stmt.query_map(params![user_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Everyone with access to the person's shared mailboxes, by name.
    pub fn team_members(&self, user_id: i64) -> Result<Vec<Member>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT DISTINCT u.id, CASE WHEN trim(u.display_name) != '' THEN trim(u.display_name) ELSE u.login END
                 FROM account_access a JOIN users u ON u.id = a.user_id
                 WHERE a.account_id IN ({SHARED}) ORDER BY 2, 1"
            ))?;
            let rows = stmt.query_map(params![user_id], |row| Ok(Member { id: row.get(0)?, name: row.get(1)? }))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Requests over the period: emails from people to shared mailboxes, and the first reply to
    /// each. A reply is one's own email from the same mailbox in the same conversation
    /// that left later. The author is found through the send queue: in "Sent" the
    /// email is shared, and only the queue remembers who wrote it.
    pub fn team_requests(&self, user_id: i64, span: Span) -> Result<Vec<Request>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT m.account_id, m.received_at, r.received_at - m.received_at,
                        coalesce((SELECT o.user_id FROM outbox o
                                  WHERE o.message_id = r.message_id AND o.message_id != '' AND o.account_id = r.account_id
                                    AND o.status = 'sent' LIMIT 1), 0)
                 FROM messages m INDEXED BY idx_messages_stats
                 LEFT JOIN messages r ON r.id = (
                     SELECT s.id FROM messages s
                     WHERE s.thread_id = m.thread_id AND s.received_at > m.received_at AND s.account_id = m.account_id
                       AND s.folder_id IN (SELECT f.id FROM folders f WHERE f.role = 'sent')
                     ORDER BY s.received_at, s.id LIMIT 1)
                 WHERE m.account_id IN ({SHARED}) AND {CAME} AND {NOT_OWN} AND m.kind = 'people' AND m.thread_id IS NOT NULL
                   AND m.received_at >= ?2 AND m.received_at < ?3
                 ORDER BY m.received_at DESC LIMIT ?4"
            ))?;
            let rows = stmt.query_map(params![user_id, span.from, span.to, ROWS_MAX], |row| {
                let wait: Option<i64> = row.get(2)?;
                Ok(Request { account_id: row.get(0)?, at: row.get(1)?, by: if wait.is_some() { row.get(3)? } else { 0 }, wait })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Who wrote how many emails from shared mailboxes: person → how many.
    /// Only emails sent through the client, and only one's own: not
    /// subscription confirmations and not site emails.
    pub fn team_wrote(&self, user_id: i64, span: Span) -> Result<Vec<(i64, i64)>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT o.user_id, count(*) FROM outbox o
                 WHERE o.account_id IN ({SHARED}) AND o.status = 'sent' AND o.kind = ''
                   AND o.send_at >= ?2 AND o.send_at < ?3
                 GROUP BY 1 ORDER BY 1"
            ))?;
            let rows = stmt.query_map(params![user_id, span.from, span.to], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many shared mailbox conversations are on each person now: person → how many.
    pub fn team_load(&self, user_id: i64) -> Result<Vec<(i64, i64)>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT s.user_id, count(*) FROM assignments s WHERE s.account_id IN ({SHARED}) GROUP BY 1 ORDER BY 1"))?;
            let rows = stmt.query_map(params![user_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many notes in the margins of emails each person left: person → how many.
    pub fn team_notes(&self, user_id: i64, span: Span) -> Result<Vec<(i64, i64)>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT c.user_id, count(*) FROM comments c
                 WHERE c.account_id IN ({SHARED}) AND c.user_id != 0 AND c.created_at >= ?2 AND c.created_at < ?3
                 GROUP BY 1 ORDER BY 1"
            ))?;
            let rows = stmt.query_map(params![user_id, span.from, span.to], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

// ── Outreach ────────────────────────────────────────────────────────────

/// One campaign email, with everything known about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendRow {
    /// The campaign id; zero means the campaign was deleted. Its email stays in
    /// the log: it left, and "how much did I send in September" must not change
    /// because campaigns were cleaned up.
    pub campaign_id: i64,
    pub step: i64,
    pub variant: i64,
    pub account_id: i64,
    pub to_addr: String,
    pub subject: String,
    pub sent_at: i64,
    pub bounced: bool,
    pub opened: bool,
    pub clicked: bool,
    /// The recipient replied, and this email was the last before their reply:
    /// the reply is credited to it, not to the chain's first email.
    pub answered: bool,
    /// A reply with interest (as the assistant read it).
    pub positive: bool,
    /// Whether the campaign counted opens and clicks: where they were not counted,
    /// "did not open" means nothing. For a deleted campaign this can no longer
    /// be known: its emails do not go into the open share.
    pub track_opens: bool,
    pub track_clicks: bool,
    /// The recipient is still in the database. Without them it is unknown whether they replied, and
    /// such an email does not go into the reply share.
    pub known: bool,
}

/// A recipient's reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyRow {
    pub campaign_id: i64,
    pub reply_at: i64,
    /// The reply kind in the assistant's words; empty means it was not read.
    pub kind: String,
    /// How many seconds passed from the first email to the reply.
    pub wait: Option<i64>,
}

/// A chain email subject as written in the campaign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSubject {
    pub campaign_id: i64,
    pub step: i64,
    pub subject: String,
    /// The second subject version; empty means there is no version.
    pub subject_b: String,
}

/// A campaign, for labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CampaignName {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub status: String,
    /// The funnel stages, from the first to the winning one; empty means no stages.
    pub stages: Vec<String>,
    /// What the campaign counts deals in.
    pub currency: String,
}

/// A deal closed during the period: won or lost, and for what amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deal {
    pub campaign_id: i64,
    pub won: bool,
    pub value: i64,
}

/// A funnel stage now: how many recipients are at it and for what amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageNow {
    pub campaign_id: i64,
    pub stage: i64,
    pub count: i64,
    pub sum: i64,
}

impl Store {
    /// The emails of the person's campaigns that left during the period, including campaigns
    /// that no longer exist: the email log survives a campaign's deletion.
    pub fn outreach_sends(&self, user_id: i64, span: Span) -> Result<Vec<SendRow>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT coalesce(c.id, 0), s.step, s.variant, s.account_id, s.to_addr, s.subject, s.sent_at,
                        s.bounced_at IS NOT NULL, s.opened_at IS NOT NULL, s.clicked_at IS NOT NULL,
                        p.reply_at IS NOT NULL AND s.id = (
                            SELECT x.id FROM campaign_sends x
                            WHERE x.prospect_id = s.prospect_id AND x.sent_at IS NOT NULL AND x.sent_at <= p.reply_at
                            ORDER BY x.sent_at DESC, x.id DESC LIMIT 1),
                        coalesce(p.reply_kind, '') = 'interested',
                        coalesce(c.track_opens, 0), coalesce(c.track_clicks, 0), p.id IS NOT NULL
                 FROM campaign_sends s
                 LEFT JOIN campaigns c ON c.id = s.campaign_id AND c.user_id = s.user_id
                 LEFT JOIN prospects p ON p.id = s.prospect_id AND p.campaign_id = c.id
                 WHERE s.user_id = ?1 AND s.sent_at >= ?2 AND s.sent_at < ?3
                 ORDER BY s.sent_at, s.id LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![user_id, span.from, span.to, ROWS_MAX], |row| {
                let answered: Option<bool> = row.get(10)?;
                let answered = answered.unwrap_or(false);
                Ok(SendRow {
                    campaign_id: row.get(0)?,
                    step: row.get(1)?,
                    variant: row.get(2)?,
                    account_id: row.get(3)?,
                    to_addr: row.get(4)?,
                    subject: row.get(5)?,
                    sent_at: row.get(6)?,
                    bounced: row.get(7)?,
                    opened: row.get(8)?,
                    clicked: row.get(9)?,
                    answered,
                    positive: answered && row.get::<_, bool>(11)?,
                    track_opens: row.get(12)?,
                    track_clicks: row.get(13)?,
                    known: row.get(14)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Whether the person has ever written with campaigns, even if the campaigns themselves are gone.
    pub fn outreach_any(&self, user_id: i64) -> Result<bool> {
        self.with_reader(|conn| Ok(conn.query_row("SELECT EXISTS (SELECT 1 FROM campaign_sends WHERE user_id = ?1)", params![user_id], |row| row.get(0))?))
    }

    /// Recipients' replies that arrived during the period.
    pub fn outreach_replies(&self, user_id: i64, span: Span) -> Result<Vec<ReplyRow>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT p.campaign_id, p.reply_at, p.reply_kind,
                        p.reply_at - (SELECT min(x.sent_at) FROM campaign_sends x WHERE x.prospect_id = p.id AND x.sent_at IS NOT NULL)
                 FROM prospects p JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = ?1
                 WHERE p.reply_at >= ?2 AND p.reply_at < ?3
                 ORDER BY p.reply_at LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![user_id, span.from, span.to, ROWS_MAX], |row| {
                Ok(ReplyRow { campaign_id: row.get(0)?, reply_at: row.get(1)?, kind: row.get(2)?, wait: row.get::<_, Option<i64>>(3)?.filter(|wait| *wait >= 0) })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How it ended during the period: how many times "agreed" and how many
    /// links went up. Taken from the recipient log: it records when.
    pub fn outreach_wins(&self, user_id: i64, span: Span) -> Result<(i64, i64)> {
        self.with_reader(|conn| {
            let (agreed, placed): (Option<i64>, Option<i64>) = conn.query_row(
                "SELECT sum(e.kind = 'manual' AND e.detail = 'agreed'), sum(e.kind = 'placed')
                 FROM prospect_events e
                 JOIN prospects p ON p.id = e.prospect_id
                 JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = ?1
                 WHERE e.created_at >= ?2 AND e.created_at < ?3 AND e.kind IN ('manual', 'placed')",
                params![user_id, span.from, span.to],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok((agreed.unwrap_or(0), placed.unwrap_or(0)))
        })
    }

    /// Why the chain stopped: reason → how many recipients. Both those
    /// who are lost and those waiting for the person's decision.
    ///
    /// A recipient belongs to one period: the one where the conversation ended.
    /// Those waiting for a decision have no such day: we put them where their
    /// last email left, and those never written to (the address was not found,
    /// a typo), where they were created.
    pub fn outreach_lost(&self, user_id: i64, span: Span) -> Result<Vec<(String, i64)>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT why, count(*) FROM (
                     SELECT p.why AS why,
                            coalesce(p.closed_at, (SELECT max(s.sent_at) FROM campaign_sends s WHERE s.prospect_id = p.id), p.created_at) AS at
                     FROM prospects p JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = ?1
                     WHERE p.status IN ('lost', 'hold') AND p.why != '')
                 WHERE at >= ?2 AND at < ?3
                 GROUP BY 1 ORDER BY 2 DESC, 1",
            )?;
            let rows = stmt.query_map(params![user_id, span.from, span.to], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Chain email subjects as written in the campaign, with substitutions.
    /// In the email log the subject lies already substituted ("A question about
    /// blog.test"), and summarising by it would give a row per
    /// recipient.
    pub fn campaign_subjects(&self, user_id: i64) -> Result<Vec<StepSubject>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT s.campaign_id, s.position, s.subject, s.subject_b
                 FROM campaign_steps s JOIN campaigns c ON c.id = s.campaign_id AND c.user_id = ?1
                 ORDER BY s.campaign_id, s.position",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok(StepSubject { campaign_id: row.get(0)?, step: row.get(1)?, subject: row.get(2)?, subject_b: row.get(3)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The person's campaigns, for labels in tables.
    pub fn campaign_names(&self, user_id: i64) -> Result<Vec<CampaignName>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare("SELECT id, name, kind, status, stages, currency FROM campaigns WHERE user_id = ?1 ORDER BY id")?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok(CampaignName {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    kind: row.get(2)?,
                    status: row.get(3)?,
                    stages: serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default(),
                    currency: row.get(5)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Deals closed during the period. A won one is "agreed" or a link
    /// went up; a lost one is someone who replied and then went to "missed".
    /// Someone silent and someone whose address does not exist were not deals.
    pub fn outreach_deals(&self, user_id: i64, span: Span) -> Result<Vec<Deal>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT p.campaign_id, p.status IN ('agreed', 'placed'), p.value
                 FROM prospects p JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = ?1
                 WHERE p.closed_at >= ?2 AND p.closed_at < ?3
                   AND (p.status IN ('agreed', 'placed') OR (p.status = 'lost' AND p.reply_at IS NOT NULL))
                 ORDER BY p.closed_at, p.id",
            )?;
            let rows = stmt.query_map(params![user_id, span.from, span.to], |row| Ok(Deal { campaign_id: row.get(0)?, won: row.get(1)?, value: row.get(2)? }))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The funnels of the person's campaigns now: stage → how many are at it and for what
    /// amount. Only those with whom the conversation goes on or is won.
    pub fn outreach_stages(&self, user_id: i64) -> Result<Vec<StageNow>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT p.campaign_id, p.stage, count(*), sum(p.value)
                 FROM prospects p JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = ?1
                 WHERE p.stage > 0 AND p.status IN ('replied', 'agreed', 'placed')
                 GROUP BY 1, 2 ORDER BY 1, 2",
            )?;
            let rows = stmt.query_map(params![user_id], |row| Ok(StageNow { campaign_id: row.get(0)?, stage: row.get(1)?, count: row.get(2)?, sum: row.get(3)? }))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

// ── Mailings ────────────────────────────────────────────────────────────

/// Issue emails over the period and the base's movement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailingCounts {
    pub sent: i64,
    pub bounced: i64,
    /// Opened and clicked: of issue emails where this was counted.
    pub opened: i64,
    pub seen: i64,
    pub clicked: i64,
    pub linked: i64,
    /// Unsubscribed right from the email, and complained.
    pub left: i64,
    pub complained: i64,
    /// The base: how many are subscribed now, how many came and left during the period.
    pub active: i64,
    pub joined: i64,
    pub gone: i64,
}

/// An issue and what became of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueRow {
    pub id: i64,
    pub list: String,
    pub subject: String,
    pub started_at: Option<i64>,
    pub sent: i64,
    pub bounced: i64,
    pub opened: i64,
    pub clicked: i64,
    pub left: i64,
    pub complained: i64,
    pub track_opens: bool,
    pub track_clicks: bool,
}

/// A subscriber counts as arrived when they confirmed the address; one imported
/// with a list, when they were imported.
const JOINED_AT: &str = "coalesce(s.confirmed_at, s.created_at)";

impl Store {
    pub fn mailing_counts(&self, user_id: i64, span: Span) -> Result<MailingCounts> {
        self.with_reader(|conn| {
            let mut out = MailingCounts::default();
            let sums: [Option<i64>; 7] = conn.query_row(
                "SELECT sum(d.bounced_at IS NOT NULL),
                        sum(i.track_opens AND d.opened_at IS NOT NULL), sum(i.track_opens),
                        sum(i.track_clicks AND d.clicked_at IS NOT NULL), sum(i.track_clicks),
                        sum(d.left_at IS NOT NULL), sum(d.complained_at IS NOT NULL)
                 FROM deliveries d
                 JOIN issues i ON i.id = d.issue_id
                 JOIN lists l ON l.id = i.list_id AND l.user_id = ?1
                 WHERE d.sent_at >= ?2 AND d.sent_at < ?3",
                params![user_id, span.from, span.to],
                |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?]),
            )?;
            let [bounced, opened, seen, clicked, linked, left, complained] = sums.map(|value| value.unwrap_or(0));
            (out.bounced, out.opened, out.seen, out.clicked, out.linked, out.left, out.complained) = (bounced, opened, seen, clicked, linked, left, complained);
            out.sent = conn.query_row(
                "SELECT count(*) FROM deliveries d JOIN issues i ON i.id = d.issue_id JOIN lists l ON l.id = i.list_id AND l.user_id = ?1
                 WHERE d.sent_at >= ?2 AND d.sent_at < ?3",
                params![user_id, span.from, span.to],
                |row| row.get(0),
            )?;
            let (active, joined, gone): (Option<i64>, Option<i64>, Option<i64>) = conn.query_row(
                &format!(
                    "SELECT sum(s.status = 'active'),
                            sum(s.status != 'pending' AND {JOINED_AT} >= ?2 AND {JOINED_AT} < ?3),
                            sum(s.left_at >= ?2 AND s.left_at < ?3)
                     FROM subscribers s JOIN lists l ON l.id = s.list_id AND l.user_id = ?1"
                ),
                params![user_id, span.from, span.to],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            (out.active, out.joined, out.gone) = (active.unwrap_or(0), joined.unwrap_or(0), gone.unwrap_or(0));
            Ok(out)
        })
    }

    /// The base's movement by day: came and left.
    pub fn subscribers_flow(&self, user_id: i64, span: Span) -> Result<(ByDay, ByDay)> {
        self.with_reader(|conn| {
            let joined = by_day(
                conn,
                &format!(
                    "SELECT ({JOINED_AT} + ?4) / 86400, count(*)
                     FROM subscribers s JOIN lists l ON l.id = s.list_id AND l.user_id = ?1
                     WHERE s.status != 'pending' AND {JOINED_AT} >= ?2 AND {JOINED_AT} < ?3 GROUP BY 1"
                ),
                user_id,
                span,
            )?;
            let gone = by_day(
                conn,
                "SELECT (s.left_at + ?4) / 86400, count(*)
                 FROM subscribers s JOIN lists l ON l.id = s.list_id AND l.user_id = ?1
                 WHERE s.left_at >= ?2 AND s.left_at < ?3 GROUP BY 1",
                user_id,
                span,
            )?;
            Ok((joined, gone))
        })
    }

    /// Issue emails by day: sent, opened, clicked. An open goes
    /// to the day the email was opened, not when it left.
    pub fn mailing_flow(&self, user_id: i64, span: Span) -> Result<(ByDay, ByDay, ByDay)> {
        self.with_reader(|conn| {
            let sql = |at: &str, also: &str| {
                format!(
                    "SELECT (d.{at} + ?4) / 86400, count(*)
                     FROM deliveries d JOIN issues i ON i.id = d.issue_id JOIN lists l ON l.id = i.list_id AND l.user_id = ?1
                     WHERE d.{at} >= ?2 AND d.{at} < ?3 {also} GROUP BY 1"
                )
            };
            Ok((
                by_day(conn, &sql("sent_at", ""), user_id, span)?,
                by_day(conn, &sql("opened_at", "AND i.track_opens = 1"), user_id, span)?,
                by_day(conn, &sql("clicked_at", "AND i.track_clicks = 1"), user_id, span)?,
            ))
        })
    }

    /// How many mailing lists the person has.
    pub fn lists_count(&self, user_id: i64) -> Result<i64> {
        self.with_reader(|conn| Ok(conn.query_row("SELECT count(*) FROM lists WHERE user_id = ?1", params![user_id], |row| row.get(0))?))
    }

    /// Issues whose emails left during the period, newest on top.
    pub fn mailing_issues(&self, user_id: i64, span: Span, limit: i64) -> Result<Vec<IssueRow>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT i.id, l.name, i.subject, i.started_at, count(*),
                        sum(d.bounced_at IS NOT NULL), sum(d.opened_at IS NOT NULL), sum(d.clicked_at IS NOT NULL),
                        sum(d.left_at IS NOT NULL), sum(d.complained_at IS NOT NULL), i.track_opens, i.track_clicks
                 FROM deliveries d
                 JOIN issues i ON i.id = d.issue_id
                 JOIN lists l ON l.id = i.list_id AND l.user_id = ?1
                 WHERE d.sent_at >= ?2 AND d.sent_at < ?3
                 GROUP BY i.id ORDER BY max(d.sent_at) DESC LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![user_id, span.from, span.to, limit], |row| {
                Ok(IssueRow {
                    id: row.get(0)?,
                    list: row.get(1)?,
                    subject: row.get(2)?,
                    started_at: row.get(3)?,
                    sent: row.get(4)?,
                    bounced: row.get(5)?,
                    opened: row.get(6)?,
                    clicked: row.get(7)?,
                    left: row.get(8)?,
                    complained: row.get(9)?,
                    track_opens: row.get(10)?,
                    track_clicks: row.get(11)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Which issue links were clicked: address → how many people.
    pub fn mailing_links(&self, user_id: i64, span: Span, limit: i64) -> Result<Vec<(String, i64)>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT il.url, count(*)
                 FROM delivery_clicks dc
                 JOIN deliveries d ON d.id = dc.delivery_id
                 JOIN issues i ON i.id = d.issue_id
                 JOIN lists l ON l.id = i.list_id AND l.user_id = ?1
                 JOIN issue_links il ON il.issue_id = d.issue_id AND il.n = dc.n
                 WHERE dc.first_at >= ?2 AND dc.first_at < ?3
                 GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![user_id, span.from, span.to, limit], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Where subscribers came from during the period: source → how many.
    pub fn subscriber_sources(&self, user_id: i64, span: Span) -> Result<Vec<(String, i64)>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT s.source, count(*)
                 FROM subscribers s JOIN lists l ON l.id = s.list_id AND l.user_id = ?1
                 WHERE s.status != 'pending' AND {JOINED_AT} >= ?2 AND {JOINED_AT} < ?3
                 GROUP BY 1 ORDER BY 2 DESC, 1"
            ))?;
            let rows = stmt.query_map(params![user_id, span.from, span.to], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Dormant subscribers: subscribed long ago and have not opened emails for `quiet`
    /// seconds (or ever). They can be counted only where opens
    /// are counted at all: otherwise everyone would turn out dormant.
    pub fn sleeping_subscribers(&self, user_id: i64, now: i64, quiet: i64) -> Result<i64> {
        self.with_reader(|conn| {
            Ok(conn.query_row(
                "SELECT count(*)
                 FROM subscribers s JOIN lists l ON l.id = s.list_id AND l.user_id = ?1
                 WHERE s.status = 'active' AND s.created_at < ?2 AND coalesce(s.seen_at, 0) < ?2
                   AND EXISTS (SELECT 1 FROM deliveries d JOIN issues i ON i.id = d.issue_id AND i.track_opens = 1
                               WHERE d.subscriber_id = s.id AND d.sent_at IS NOT NULL)",
                params![user_id, now - quiet],
                |row| row.get(0),
            )?)
        })
    }
}

// ── Deliverability ──────────────────────────────────────────────────────

/// The results of "inbox or spam" checks for a day.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeDay {
    pub day: i64,
    pub inbox: i64,
    pub spam: i64,
    /// Carried off to another folder or did not arrive at all.
    pub other: i64,
}

/// Everything the client sent itself: campaigns, issues, site emails. One
/// row is one email: when it left, to whom, whether it bounced and whether there were complaints.
const BULK: &str = "
    SELECT s.sent_at AS sent_at, s.to_addr AS to_addr, s.bounced_at AS bounced_at, NULL AS complained_at
    FROM campaign_sends s WHERE s.user_id = ?1
    UNION ALL
    SELECT d.sent_at, d.to_addr, d.bounced_at, d.complained_at
    FROM deliveries d JOIN issues i ON i.id = d.issue_id JOIN lists l ON l.id = i.list_id AND l.user_id = ?1
    UNION ALL
    SELECT a.sent_at, a.to_addr, a.bounced_at, NULL FROM api_sends a WHERE a.user_id = ?1";

impl Store {
    /// Where delivery check emails landed, by day.
    pub fn probes_by_day(&self, user_id: i64, span: Span) -> Result<Vec<ProbeDay>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT (p.sent_at + ?4) / 86400, sum(p.verdict = 'inbox'), sum(p.verdict = 'spam'), sum(p.verdict IN ('other', 'missing'))
                 FROM delivery_probes p
                 WHERE p.user_id = ?1 AND p.verdict != '' AND p.sent_at >= ?2 AND p.sent_at < ?3
                 GROUP BY 1 ORDER BY 1",
            )?;
            let rows = stmt.query_map(params![user_id, span.from, span.to, span.shift], |row| {
                Ok(ProbeDay { day: row.get(0)?, inbox: row.get(1)?, spam: row.get(2)?, other: row.get(3)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// One's own bulk emails by day: sent, bounced, complained.
    pub fn bulk_flow(&self, user_id: i64, span: Span) -> Result<(ByDay, ByDay, ByDay)> {
        self.with_reader(|conn| {
            let sent = by_day(
                conn,
                &format!("SELECT (sent_at + ?4) / 86400, count(*) FROM ({BULK}) WHERE sent_at >= ?2 AND sent_at < ?3 GROUP BY 1"),
                user_id,
                span,
            )?;
            let bounced = by_day(
                conn,
                &format!("SELECT (bounced_at + ?4) / 86400, count(*) FROM ({BULK}) WHERE bounced_at >= ?2 AND bounced_at < ?3 GROUP BY 1"),
                user_id,
                span,
            )?;
            let complained = by_day(
                conn,
                &format!("SELECT (complained_at + ?4) / 86400, count(*) FROM ({BULK}) WHERE complained_at >= ?2 AND complained_at < ?3 GROUP BY 1"),
                user_id,
                span,
            )?;
            Ok((sent, bounced, complained))
        })
    }

    /// One's own bulk emails by recipient domain: domain → sent,
    /// bounced, complained. `analytics` folds them by service.
    pub fn bulk_domains(&self, user_id: i64, span: Span) -> Result<Vec<(String, i64, i64, i64)>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT lower(substr(to_addr, instr(to_addr, '@') + 1)), count(*), sum(bounced_at IS NOT NULL), sum(complained_at IS NOT NULL)
                 FROM ({BULK}) WHERE sent_at >= ?2 AND sent_at < ?3 GROUP BY 1"
            ))?;
            let rows = stmt.query_map(params![user_id, span.from, span.to], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// DMARC reports by day: how many emails on behalf of one's own domains passed
    /// the check and how many did not. The domains of the mailboxes open to the person are taken.
    pub fn dmarc_by_day(&self, user_id: i64, span: Span) -> Result<(ByDay, ByDay)> {
        self.with_reader(|conn| {
            let sql = |passed: &str| {
                format!(
                    "SELECT (r.end_at + ?4) / 86400, sum(r.count)
                     FROM dmarc_rows r JOIN account_access acc ON acc.account_id = r.account_id AND acc.user_id = ?1
                     WHERE r.end_at >= ?2 AND r.end_at < ?3 AND {passed} GROUP BY 1"
                )
            };
            // An email passed if at least one of the two checks matched: that is how DMARC itself counts.
            let passed = by_day(conn, &sql("(r.dkim = 'pass' OR r.spf = 'pass')"), user_id, span)?;
            let failed = by_day(conn, &sql("NOT (r.dkim = 'pass' OR r.spf = 'pass')"), user_id, span)?;
            Ok((passed, failed))
        })
    }

    /// Warm-up: how many of one's own warm-up emails landed in spam during the period.
    pub fn warmup_spam(&self, user_id: i64, span: Span) -> Result<(i64, i64)> {
        self.with_reader(|conn| {
            let (sent, spam): (i64, Option<i64>) = conn.query_row(
                "SELECT count(*), sum(w.was_spam)
                 FROM warmup_log w JOIN account_access acc ON acc.account_id = w.from_account AND acc.user_id = ?1
                 WHERE w.sent_at >= ?2 AND w.sent_at < ?3 AND w.handled_at IS NOT NULL",
                params![user_id, span.from, span.to],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok((sent, spam.unwrap_or(0)))
        })
    }
}

// ── Assistant ───────────────────────────────────────────────────────────

/// The assistant's spending for one task or model, or all at once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssistUse {
    /// The task or model; empty for the total.
    pub name: String,
    pub calls: i64,
    pub failed: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
}

impl Store {
    /// Whether the person has ever used the assistant.
    pub fn assist_any(&self, user_id: i64) -> Result<bool> {
        self.with_reader(|conn| Ok(conn.query_row("SELECT EXISTS (SELECT 1 FROM assist_usage WHERE user_id = ?1)", params![user_id], |row| row.get(0))?))
    }

    /// Spending over the period, summarised by task (`what`) or by model
    /// (`model`); `None` means one row. On top is what was asked about most often.
    pub fn assist_use(&self, user_id: i64, span: Span, by: Option<&str>) -> Result<Vec<AssistUse>> {
        // The column name comes only from our own list: it goes into the query as text.
        let column = match by {
            Some("what") => "what",
            Some("model") => "model",
            _ => "''",
        };
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {column}, sum(calls), sum(failed), sum(tokens_in), sum(tokens_out)
                 FROM assist_usage WHERE user_id = ?1 AND hour >= ?2 - ?2 % 3600 AND hour < ?3
                 GROUP BY 1 ORDER BY 2 DESC, 1"
            ))?;
            let rows = stmt.query_map(params![user_id, span.from, span.to], |row| {
                Ok(AssistUse { name: row.get(0)?, calls: row.get(1)?, failed: row.get(2)?, tokens_in: row.get(3)?, tokens_out: row.get(4)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Assistant calls by day: how many in total and how many ended in a refusal.
    pub fn assist_flow(&self, user_id: i64, span: Span) -> Result<(ByDay, ByDay)> {
        self.with_reader(|conn| {
            let sql = |column: &str| {
                format!(
                    "SELECT (hour + ?4) / 86400, sum({column}) FROM assist_usage
                     WHERE user_id = ?1 AND hour >= ?2 - ?2 % 3600 AND hour < ?3 GROUP BY 1 HAVING sum({column}) > 0"
                )
            };
            Ok((by_day(conn, &sql("calls"), user_id, span)?, by_day(conn, &sql("failed"), user_id, span)?))
        })
    }
}

// ── Site emails ─────────────────────────────────────────────────────────

/// The emails of one site key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFlow {
    pub name: String,
    pub asked: i64,
    pub sent: i64,
    pub failed: i64,
    pub bounced: i64,
}

impl Store {
    /// Site emails by day: accepted from the site and bounced.
    pub fn site_flow(&self, user_id: i64, span: Span) -> Result<(ByDay, ByDay)> {
        self.with_reader(|conn| {
            let asked = by_day(
                conn,
                "SELECT (a.queued_at + ?4) / 86400, count(*) FROM api_sends a WHERE a.user_id = ?1 AND a.queued_at >= ?2 AND a.queued_at < ?3 GROUP BY 1",
                user_id,
                span,
            )?;
            let bounced = by_day(
                conn,
                "SELECT (a.bounced_at + ?4) / 86400, count(*) FROM api_sends a WHERE a.user_id = ?1 AND a.bounced_at >= ?2 AND a.bounced_at < ?3 GROUP BY 1",
                user_id,
                span,
            )?;
            Ok((asked, bounced))
        })
    }

    /// How many site keys the person has.
    pub fn site_keys_count(&self, user_id: i64) -> Result<i64> {
        self.with_reader(|conn| Ok(conn.query_row("SELECT count(*) FROM api_keys WHERE user_id = ?1", params![user_id], |row| row.get(0))?))
    }

    /// Site emails by key. A revoked key stays as a row while
    /// it has emails in the period, without a name.
    pub fn site_keys(&self, user_id: i64, span: Span) -> Result<Vec<KeyFlow>> {
        self.with_reader(|conn| {
            let mut stmt = conn.prepare(
                "SELECT coalesce(k.name, ''), count(*), sum(a.sent_at IS NOT NULL), sum(coalesce(a.failed, '') != ''), sum(a.bounced_at IS NOT NULL)
                 FROM api_sends a LEFT JOIN api_keys k ON k.id = a.key_id
                 WHERE a.user_id = ?1 AND a.queued_at >= ?2 AND a.queued_at < ?3
                 GROUP BY a.key_id ORDER BY 2 DESC",
            )?;
            let rows = stmt.query_map(params![user_id, span.from, span.to], |row| {
                Ok(KeyFlow { name: row.get(0)?, asked: row.get(1)?, sent: row.get(2)?, failed: row.get(3)?, bounced: row.get(4)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::{FolderRole, Role, Security};
    use crate::store::users::NewAccount;

    const HOUR: i64 = 3600;
    const DAY: i64 = 86_400;
    /// The test's "now" is midnight UTC: days are counted in one's head.
    const NOW: i64 = 20_000 * DAY;

    /// The last thirty days and the thirty before them.
    fn span() -> Span {
        Span { from: NOW - 30 * DAY, to: NOW, shift: 0 }
    }

    /// The number of the day `ago` days ago.
    fn day(ago: i64) -> i64 {
        20_000 - ago
    }

    /// Two people, each with their own mailbox: everything counted for one
    /// must not be visible to the other.
    struct Stand {
        store: Store,
        derek: i64,
        olga: i64,
        mailbox: i64,
        other: i64,
        inbox: i64,
        sent: i64,
        trash: i64,
        junk: i64,
        other_inbox: i64,
    }

    fn stand() -> Stand {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", Role::User).unwrap();
        let account = |user_id: i64, email: &str| {
            store
                .create_account(
                    &crate::crypto::MasterKey::for_tests(),
                    &NewAccount {
                        user_id,
                        label: email.into(),
                        email: email.into(),
                        color: "#000000".into(),
                        imap_host: "127.0.0.1".into(),
                        imap_port: 993,
                        imap_security: Security::Tls,
                        imap_user: email.into(),
                        imap_password: "p".into(),
                        smtp_host: "127.0.0.1".into(),
                        smtp_port: 465,
                        smtp_security: Security::Tls,
                        smtp_user: email.into(),
                        smtp_password: "p".into(),
                        imap_trust: None,
                        smtp_trust: None,
                    },
                )
                .unwrap()
        };
        let (mailbox, other) = (account(derek, "info@fornax.test"), account(olga, "olga@other.test"));
        let folder = |account: i64, path: &str, role: FolderRole| store.upsert_folder(account, path, path, "/", Some(role), true, Some(1)).unwrap().0;
        let (inbox, sent) = (folder(mailbox, "INBOX", FolderRole::Inbox), folder(mailbox, "Sent", FolderRole::Sent));
        let (trash, junk) = (folder(mailbox, "Trash", FolderRole::Trash), folder(mailbox, "Junk", FolderRole::Junk));
        let other_inbox = folder(other, "INBOX", FolderRole::Inbox);
        Stand { store, derek, olga, mailbox, other, inbox, sent, trash, junk, other_inbox }
    }

    impl Stand {
        /// Seeds rows as is: the test names every time itself.
        fn sql(&self, sql: &str) {
            let sql = sql
                .replace("{derek}", &self.derek.to_string())
                .replace("{olga}", &self.olga.to_string())
                .replace("{box}", &self.mailbox.to_string())
                .replace("{other}", &self.other.to_string());
            self.store.with_conn(|conn| Ok(conn.execute_batch(&sql)?)).unwrap();
        }

        /// An email in a folder: from whom, when, of which kind and from which conversation.
        fn letter(&self, folder: i64, from: &str, name: &str, at: i64, kind: &str, thread: i64) -> String {
            self.store
                .with_conn(|conn| {
                    let account: i64 = conn.query_row("SELECT account_id FROM folders WHERE id = ?1", params![folder], |row| row.get(0))?;
                    let uid: i64 = conn.query_row("SELECT coalesce(max(uid), 0) + 1 FROM messages WHERE folder_id = ?1", params![folder], |row| row.get(0))?;
                    let number = format!("<{folder}-{uid}@test>");
                    conn.execute(
                        "INSERT INTO messages (account_id, folder_id, uid, message_id, thread_id, from_addr, from_name, received_at, indexed_at, kind)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)",
                        params![account, folder, uid, number, thread, from, name, at, kind],
                    )?;
                    Ok(number)
                })
                .unwrap()
        }
    }

    /// Derek's mail for a month: three people write, he replied to two.
    fn seed_mail(s: &Stand) {
        // Tom asked: the reply left forty minutes later.
        s.letter(s.inbox, "tom@becker.test", "Tom Becker", NOW - 2 * DAY + 10 * HOUR, "people", 1);
        s.letter(s.sent, "info@fornax.test", "", NOW - 2 * DAY + 10 * HOUR + 2400, "people", 1);
        // Tom asked again: no reply yet.
        s.letter(s.inbox, "Tom@Becker.test", "", NOW - DAY, "people", 2);
        // Olga got a reply five hours later.
        s.letter(s.inbox, "olga@partner.test", "Olga", NOW - 5 * DAY + 15 * HOUR, "people", 3);
        s.letter(s.sent, "info@fornax.test", "", NOW - 5 * DAY + 20 * HOUR, "people", 3);
        // A newsletter and a notification: arrived, but no reply is expected.
        s.letter(s.inbox, "digest@media.test", "Digest", NOW - 3 * DAY + 8 * HOUR, "news", 4);
        s.letter(s.inbox, "noreply@bank.test", "Bank", NOW - 3 * DAY + 9 * HOUR, "auto", 5);
        // Trash and spam are not "arrived".
        s.letter(s.trash, "old@gone.test", "", NOW - 3 * DAY, "people", 6);
        s.letter(s.junk, "win@casino.test", "", NOW - 3 * DAY, "people", 7);
        // An email to oneself is not either.
        s.letter(s.inbox, "info@fornax.test", "", NOW - 4 * DAY, "people", 8);
        // The previous period: one email from a person, without a reply.
        s.letter(s.inbox, "old@client.test", "Old client", NOW - 40 * DAY, "people", 9);
        // Someone else's mailbox.
        s.letter(s.other_inbox, "tom@becker.test", "Tom Becker", NOW - 2 * DAY, "people", 10);
    }

    #[test]
    fn mail_is_counted_by_ones_own_mailboxes() {
        let s = stand();
        seed_mail(&s);
        // A campaign email lies in "Sent" but does not count as "written".
        let robot = s.letter(s.sent, "info@fornax.test", "", NOW - 2 * DAY, "people", 11);
        s.sql(&format!(
            "INSERT INTO campaigns (id, user_id, name, created_at) VALUES (1, {{derek}}, 'Links', 0);
             INSERT INTO prospects (id, campaign_id, domain, created_at) VALUES (1, 1, 'x.test', 0);
             INSERT INTO campaign_sends (user_id, campaign_id, prospect_id, step, account_id, to_addr, message_id, token, queued_at, sent_at)
             VALUES ({{derek}}, 1, 1, 1, {{box}}, 'a@x.test', '{robot}', 't', {at}, {at});",
            at = NOW - 2 * DAY
        ));

        let counts = s.store.mail_counts(s.derek, span()).unwrap();
        assert_eq!(counts, MailCounts { came: 5, people: 3, news: 1, auto: 1, sent: 2 });
        assert_eq!(s.store.mail_counts(s.derek, span().before()).unwrap(), MailCounts { came: 1, people: 1, ..MailCounts::default() });
        // Olga sees only her own mailbox.
        assert_eq!(s.store.mail_counts(s.olga, span()).unwrap(), MailCounts { came: 1, people: 1, ..MailCounts::default() });

        let (came, sent) = s.store.mail_flow(s.derek, span()).unwrap();
        assert_eq!(came, vec![(day(5), 1), (day(3), 2), (day(2), 1), (day(1), 1)]);
        assert_eq!(sent, vec![(day(5), 1), (day(2), 1)]);

        // Who writes: an address is folded regardless of case, the name is whatever it is.
        let senders = s.store.mail_senders(s.derek, span(), 10).unwrap();
        assert_eq!(
            senders,
            vec![
                Sender { address: "tom@becker.test".into(), name: "Tom Becker".into(), count: 2 },
                Sender { address: "olga@partner.test".into(), name: "Olga".into(), count: 1 },
            ]
        );
        assert_eq!(s.store.mail_senders(s.derek, span(), 1).unwrap().len(), 1);

        assert_eq!(s.store.mail_boxes(s.derek, span()).unwrap(), vec![BoxFlow { account_id: s.mailbox, email: "info@fornax.test".into(), came: 5, sent: 2 }]);
        assert_eq!(s.store.mail_boxes(s.olga, span()).unwrap(), vec![BoxFlow { account_id: s.other, email: "olga@other.test".into(), came: 1, sent: 0 }]);

        // Hours only for emails from people: newsletters arrive on a schedule and
        // say nothing about people.
        let hours = s.store.mail_hours(s.derek, span()).unwrap();
        assert_eq!((hours[0], hours[10], hours[15], hours.iter().sum::<i64>()), (1, 1, 1, 3));

        // How long people waited for a reply, from fresh to old; Tom's second email is still waiting.
        assert_eq!(s.store.mail_waits(s.derek, span()).unwrap(), Waits { answered: vec![2400, 5 * HOUR], unanswered: 1 });
        assert_eq!(s.store.mail_waits(s.derek, span().before()).unwrap(), Waits { answered: vec![], unanswered: 1 });
    }

    #[test]
    fn days_are_counted_in_the_persons_zone() {
        let s = stand();
        // Half past ten in the evening UTC is already tomorrow in Moscow.
        s.letter(s.inbox, "tom@becker.test", "", NOW - 2 * DAY + 22 * HOUR + 1800, "people", 1);
        let moscow = Span { from: NOW - 30 * DAY - 3 * HOUR, to: NOW - 3 * HOUR, shift: 3 * HOUR };
        assert_eq!(s.store.mail_flow(s.derek, span()).unwrap().0, vec![(day(2), 1)]);
        assert_eq!(s.store.mail_flow(s.derek, moscow).unwrap().0, vec![(day(1), 1)]);
        let hours = s.store.mail_hours(s.derek, moscow).unwrap();
        assert_eq!((hours[1], hours[22]), (1, 0));
        // An email of the last three hours of the day UTC is already beyond Moscow's "today".
        s.letter(s.inbox, "tom@becker.test", "", NOW - HOUR, "people", 2);
        assert_eq!((s.store.mail_counts(s.derek, span()).unwrap().came, s.store.mail_counts(s.derek, moscow).unwrap().came), (2, 1));
    }

    /// Two of Derek's campaigns and someone else's.
    fn seed_outreach(s: &Stand) {
        let at = |days: i64| NOW - days * DAY;
        s.sql(&format!(
            "INSERT INTO campaigns (id, user_id, name, kind, track_opens, track_clicks, created_at) VALUES
                (1, {{derek}}, 'Links', 'links', 1, 0, 0), (2, {{derek}}, 'Partners', 'plain', 0, 0, 0), (3, {{olga}}, 'Foreign', 'plain', 1, 1, 0);
             INSERT INTO campaign_steps (campaign_id, position, subject, subject_b, created_at) VALUES
                (1, 1, 'A question about {{{{domain}}}}', 'Material for {{{{domain}}}}', 0), (1, 2, '', '', 0), (2, 1, 'Partnership', '', 0);
             INSERT INTO prospects (id, campaign_id, domain, email, status, why, reply_kind, reply_at, created_at) VALUES
                (1, 1, 'a.test', 'a@gmail.com',   'agreed',  '',         'interested', {r1},  {old}),
                (2, 1, 'b.test', 'b@outlook.com', 'writing', '',         '',           NULL,  {old}),
                (3, 1, 'c.test', 'c@site.test',   'lost',    'bounced',  '',           NULL,  {old}),
                (4, 1, 'd.test', 'd@yandex.ru',   'lost',    'declined', 'declined',   {r4},  {old}),
                (5, 1, 'e.test', 'e@gmail.com',   'replied', '',         'question',   {r5},  {old}),
                (6, 2, 'f.test', 'f@firm.test',   'replied', '',         '',           {r6},  {old}),
                (7, 3, 'g.test', 'g@x.test',      'writing', '',         '',           NULL,  {old}),
                -- The address was not found back in the previous period: there was no email at all.
                (8, 2, 'h.test', '',              'lost',    'not_found', '',          NULL,  {d40}),
                -- Waiting for the person's decision: not enough data for an email.
                (9, 2, 'i.test', 'i@firm.test',   'hold',    'gap',      '',           NULL,  {d2});
             INSERT INTO campaign_sends (user_id, campaign_id, prospect_id, step, variant, account_id, to_addr, subject, token, queued_at, sent_at, bounced_at, opened_at) VALUES
                ({{derek}}, 1, 1, 1, 0, {{box}},   'a@gmail.com',   'A question about a.test', 's1', {d10}, {d10}, NULL,  {d10}),
                ({{derek}}, 1, 1, 2, 0, {{box}},   'a@gmail.com',   'Re: A question',          's2', {d5},  {d5},  NULL,  {d5}),
                ({{derek}}, 1, 2, 1, 1, {{box}},   'b@outlook.com', 'Material for b.test',     's3', {d10}, {d10}, NULL,  NULL),
                ({{derek}}, 1, 3, 1, 0, {{box}},   'c@site.test',   'A question about c.test', 's4', {d9},  {d9},  {d9},  NULL),
                ({{derek}}, 1, 4, 1, 1, {{box}},   'd@yandex.ru',   'Material for d.test',     's5', {d8},  {d8},  NULL,  NULL),
                ({{derek}}, 1, 5, 1, 0, {{box}},   'e@gmail.com',   'A question about e.test', 's6', {d40}, {d40}, NULL,  NULL),
                ({{derek}}, 2, 6, 1, 0, {{box}},   'f@firm.test',   'Partnership',             's7', {d2},  {d2},  NULL,  {d2}),
                ({{olga}},  3, 7, 1, 0, {{other}}, 'g@x.test',      'Foreign',                 's8', {d2},  {d2},  NULL,  NULL),
                -- An email in the queue has not left yet and does not count.
                ({{derek}}, 1, 2, 2, 1, {{box}},   'b@outlook.com', 'Re: Material',            's9', {d2},  NULL,  NULL,  NULL);
             INSERT INTO prospect_events (prospect_id, kind, detail, created_at) VALUES
                (1, 'manual', 'agreed', {d2}), (1, 'placed', '', {d1}), (1, 'manual', 'note', {d1}), (5, 'manual', 'agreed', {d34}), (7, 'placed', '', {d1});",
            old = at(60),
            r1 = at(3),
            r4 = at(7),
            r5 = at(35),
            r6 = at(1),
            d1 = at(1),
            d2 = at(2),
            d5 = at(5),
            d8 = at(8),
            d9 = at(9),
            d10 = at(10),
            d34 = at(34),
            d40 = at(40),
        ));
    }

    #[test]
    fn outreach_knows_everything_about_every_email() {
        let s = stand();
        seed_outreach(&s);

        let sends = s.store.outreach_sends(s.derek, span()).unwrap();
        let seen: Vec<(&str, i64, i64, bool, bool, bool, bool)> = sends.iter().map(|r| (r.to_addr.as_str(), r.step, r.variant, r.bounced, r.opened, r.answered, r.positive)).collect();
        assert_eq!(
            seen,
            vec![
                // From old to fresh. A reply is credited to the email after which
                // it arrived: for the first recipient that is the chain's second email.
                ("a@gmail.com", 1, 0, false, true, false, false),
                ("b@outlook.com", 1, 1, false, false, false, false),
                ("c@site.test", 1, 0, true, false, false, false),
                ("d@yandex.ru", 1, 1, false, false, true, false),
                ("a@gmail.com", 2, 0, false, true, true, true),
                ("f@firm.test", 1, 0, false, true, true, false),
            ]
        );
        // Whether opens were counted is known by the campaign, not by the email.
        assert_eq!(sends.iter().map(|r| (r.campaign_id, r.track_opens, r.track_clicks)).collect::<std::collections::BTreeSet<_>>(), [(1, true, false), (2, false, false)].into());
        assert_eq!(sends[0].subject, "A question about a.test");

        // The summary: opens only from emails where they were counted; people without the one whose email bounced.
        let all = crate::analytics::total(&sends);
        assert_eq!((all.sent, all.bounced, all.seen, all.opened, all.linked, all.answered, all.positive, all.reached), (6, 1, 5, 2, 0, 3, 1, 4));
        let old = crate::analytics::total(&s.store.outreach_sends(s.derek, span().before()).unwrap());
        assert_eq!((old.sent, old.answered, old.reached), (1, 1, 1));
        // Someone else's campaign is visible only to its owner.
        assert_eq!(s.store.outreach_sends(s.olga, span()).unwrap().iter().map(|r| r.to_addr.as_str()).collect::<Vec<_>>(), vec!["g@x.test"]);

        let replies = s.store.outreach_replies(s.derek, span()).unwrap();
        assert_eq!(
            replies,
            vec![
                ReplyRow { campaign_id: 1, reply_at: NOW - 7 * DAY, kind: "declined".into(), wait: Some(DAY) },
                // The time is from the chain's first email, not from the last.
                ReplyRow { campaign_id: 1, reply_at: NOW - 3 * DAY, kind: "interested".into(), wait: Some(7 * DAY) },
                ReplyRow { campaign_id: 2, reply_at: NOW - DAY, kind: String::new(), wait: Some(DAY) },
            ]
        );
        assert_eq!(s.store.outreach_replies(s.derek, span().before()).unwrap().len(), 1);
        assert!(s.store.outreach_replies(s.olga, span()).unwrap().is_empty());

        // "Agreed" and "link went up" come from the recipient log; a note there is not a result.
        assert_eq!(s.store.outreach_wins(s.derek, span()).unwrap(), (1, 1));
        assert_eq!(s.store.outreach_wins(s.derek, span().before()).unwrap(), (1, 0));
        assert_eq!(s.store.outreach_wins(s.olga, span()).unwrap(), (0, 1));

        // Why the chain stopped. The recipient was created long ago, but the email to them
        // bounced this week: they belong to this period, and only to it.
        assert_eq!(s.store.outreach_lost(s.derek, span()).unwrap(), vec![("bounced".to_string(), 1), ("declined".to_string(), 1), ("gap".to_string(), 1)]);
        assert_eq!(s.store.outreach_lost(s.derek, span().before()).unwrap(), vec![("not_found".to_string(), 1)]);
        assert!(s.store.outreach_lost(s.olga, span()).unwrap().is_empty());

        let names = s.store.campaign_names(s.derek).unwrap();
        assert_eq!(names.iter().map(|c| (c.id, c.name.as_str(), c.kind.as_str())).collect::<Vec<_>>(), vec![(1, "Links", "links"), (2, "Partners", "plain")]);
        assert!(names.iter().all(|c| c.stages.is_empty() && c.currency.is_empty()));
        let subjects = s.store.campaign_subjects(s.derek).unwrap();
        assert_eq!(
            subjects.iter().map(|x| (x.campaign_id, x.step, x.subject.as_str(), x.subject_b.as_str())).collect::<Vec<_>>(),
            vec![(1, 1, "A question about {{domain}}", "Material for {{domain}}"), (1, 2, "", ""), (2, 1, "Partnership", "")]
        );
        assert!(s.store.campaign_subjects(s.olga).unwrap().is_empty());
        assert!(s.store.outreach_any(s.derek).unwrap() && !s.store.outreach_any(999).unwrap());
    }

    #[test]
    fn a_deleted_campaigns_emails_stay_in_the_count() {
        let s = stand();
        seed_outreach(&s);
        s.store.delete_campaign(s.derek, 1).unwrap();

        // The campaign is gone: its emails stayed in the log, under id zero.
        let sends = s.store.outreach_sends(s.derek, span()).unwrap();
        assert_eq!(sends.iter().map(|r| (r.campaign_id, r.to_addr.as_str(), r.known)).collect::<Vec<_>>(), vec![
            (0, "a@gmail.com", false),
            (0, "b@outlook.com", false),
            (0, "c@site.test", false),
            (0, "d@yandex.ru", false),
            (0, "a@gmail.com", false),
            (2, "f@firm.test", true),
        ]);
        // What left and what bounced is known; who replied and opened no longer is,
        // and only emails about which this is known go into the shares.
        let all = crate::analytics::total(&sends);
        assert_eq!((all.sent, all.bounced, all.seen, all.opened, all.answered, all.reached), (6, 1, 0, 0, 1, 1));
        assert!(sends.iter().filter(|r| r.campaign_id == 0).all(|r| !r.track_opens && !r.answered));
        assert_eq!(s.store.campaign_names(s.derek).unwrap().len(), 1);
        // And someone else's campaign is still someone else's.
        assert_eq!(s.store.outreach_sends(s.olga, span()).unwrap().iter().map(|r| r.campaign_id).collect::<Vec<_>>(), vec![3]);
    }

    /// Derek's list with two issues, and someone else's list.
    fn seed_mailings(s: &Stand) {
        let at = |days: i64| NOW - days * DAY;
        s.sql(&format!(
            "INSERT INTO lists (id, user_id, name, key, created_at) VALUES (1, {{derek}}, 'News', 'k1', 0), (2, {{olga}}, 'Foreign', 'k2', 0);
             INSERT INTO subscribers (id, list_id, email, token, status, source, created_at, confirmed_at, left_at, seen_at) VALUES
                -- With us for long and has opened nothing for a hundred days: dormant.
                (1, 1, 'a@x.test', 't1', 'active',       'form',   {d200}, {d200}, NULL, {d100}),
                -- Imported ten days ago.
                (2, 1, 'b@x.test', 't2', 'active',       'import', {d10},  NULL,   NULL, {d2}),
                -- Unsubscribed four days ago.
                (3, 1, 'c@x.test', 't3', 'unsubscribed', 'form',   {d50},  {d50},  {d4}, NULL),
                -- Did not confirm the address: not a subscriber yet.
                (4, 1, 'd@x.test', 't4', 'pending',      'form',   {d3},   NULL,   NULL, NULL),
                -- Passed by a site six days ago, confirmed five days ago.
                (5, 1, 'e@gmail.com', 't5', 'active',    'api',    {d6},   {d5},   NULL, NULL),
                (6, 2, 'z@x.test', 't6', 'active',       'form',   {d5},   {d5},   NULL, NULL);
             INSERT INTO issues (id, list_id, subject, track_opens, track_clicks, created_at, started_at) VALUES
                (1, 1, 'Autumn issue', 1, 1, {d9}, {d8}), (2, 1, 'Without counting', 0, 0, {d3}, {d3}), (3, 2, 'Foreign issue', 1, 1, {d3}, {d3});
             INSERT INTO deliveries (id, issue_id, subscriber_id, token, to_addr, queued_at, sent_at, bounced_at, opened_at, clicked_at, left_at, complained_at) VALUES
                (1, 1, 1, 'd1', 'a@x.test',    {d8}, {d8}, NULL,       NULL,       NULL, NULL, NULL),
                (2, 1, 2, 'd2', 'b@x.test',    {d8}, {d8}, NULL,       {d7},       {d7}, NULL, NULL),
                (3, 1, 3, 'd3', 'c@x.test',    {d8}, {d8}, NULL,       {d8} + 3600, {d6}, {d4}, NULL),
                (4, 1, 5, 'd4', 'e@gmail.com', {d8}, {d8}, {d8} + 60,  NULL,       NULL, NULL, NULL),
                -- An issue without open counting: 'opened' means nothing for it.
                (5, 2, 2, 'd5', 'b@x.test',    {d3}, {d3}, NULL,       {d3},       NULL, NULL, {d2}),
                (6, 3, 6, 'd6', 'z@x.test',    {d3}, {d3}, NULL,       {d3},       {d3}, NULL, NULL);
             INSERT INTO issue_links (issue_id, n, url) VALUES (1, 1, 'https://fornax.test/a'), (1, 2, 'https://fornax.test/b'), (3, 1, 'https://other.test/');
             INSERT INTO delivery_clicks (delivery_id, n, clicks, first_at) VALUES (2, 1, 3, {d7}), (2, 2, 1, {d7}), (3, 1, 1, {d6}), (6, 1, 1, {d3});",
            d2 = at(2),
            d3 = at(3),
            d4 = at(4),
            d5 = at(5),
            d6 = at(6),
            d7 = at(7),
            d8 = at(8),
            d9 = at(9),
            d10 = at(10),
            d50 = at(50),
            d100 = at(100),
            d200 = at(200),
        ));
    }

    #[test]
    fn mailings_count_the_base_and_issue_emails() {
        let s = stand();
        seed_mailings(&s);

        let counts = s.store.mailing_counts(s.derek, span()).unwrap();
        assert_eq!(
            counts,
            MailingCounts { sent: 5, bounced: 1, opened: 2, seen: 4, clicked: 2, linked: 4, left: 1, complained: 1, active: 3, joined: 2, gone: 1 }
        );
        // There were no emails in the previous period; subscribed is a number for now, it does not depend on the period.
        assert_eq!(s.store.mailing_counts(s.derek, span().before()).unwrap(), MailingCounts { active: 3, joined: 1, ..MailingCounts::default() });
        assert_eq!(s.store.mailing_counts(s.olga, span()).unwrap(), MailingCounts { sent: 1, opened: 1, seen: 1, clicked: 1, linked: 1, active: 1, joined: 1, ..MailingCounts::default() });
        assert_eq!((s.store.lists_count(s.derek).unwrap(), s.store.lists_count(999).unwrap()), (1, 0));

        // Arrived: when they confirmed the address; imported with a list, when imported.
        let (joined, gone) = s.store.subscribers_flow(s.derek, span()).unwrap();
        assert_eq!((joined, gone), (vec![(day(10), 1), (day(5), 1)], vec![(day(4), 1)]));
        assert_eq!(s.store.subscriber_sources(s.derek, span()).unwrap(), vec![("api".to_string(), 1), ("import".to_string(), 1)]);

        // An open goes to the day the email was opened; an issue without open counting does not go into it.
        let (sent, opened, clicked) = s.store.mailing_flow(s.derek, span()).unwrap();
        assert_eq!(sent, vec![(day(8), 4), (day(3), 1)]);
        assert_eq!(opened, vec![(day(8), 1), (day(7), 1)]);
        assert_eq!(clicked, vec![(day(7), 1), (day(6), 1)]);

        let issues = s.store.mailing_issues(s.derek, span(), 20).unwrap();
        assert_eq!(
            issues.iter().map(|i| (i.id, i.subject.as_str(), i.list.as_str(), i.sent, i.bounced, i.opened, i.clicked, i.left, i.complained, i.track_opens)).collect::<Vec<_>>(),
            vec![(2, "Without counting", "News", 1, 0, 1, 0, 0, 1, false), (1, "Autumn issue", "News", 4, 1, 2, 2, 1, 0, true)]
        );
        assert_eq!(s.store.mailing_issues(s.derek, span(), 1).unwrap().len(), 1);
        assert!(s.store.mailing_issues(s.derek, span().before(), 20).unwrap().is_empty());

        // Links: how many people clicked, not how many times they clicked.
        assert_eq!(s.store.mailing_links(s.derek, span(), 15).unwrap(), vec![("https://fornax.test/a".to_string(), 2), ("https://fornax.test/b".to_string(), 1)]);
        assert_eq!(s.store.mailing_links(s.olga, span(), 15).unwrap(), vec![("https://other.test/".to_string(), 1)]);

        // Dormant is someone subscribed long ago, who has not opened for long and was sent emails with open counting.
        assert_eq!(s.store.sleeping_subscribers(s.derek, NOW, 90 * DAY).unwrap(), 1);
        assert_eq!(s.store.sleeping_subscribers(s.derek, NOW, 150 * DAY).unwrap(), 0);
        assert_eq!(s.store.sleeping_subscribers(s.olga, NOW, 90 * DAY).unwrap(), 0);
    }

    /// Delivery checks, DMARC reports, warm-up and site emails.
    fn seed_delivery(s: &Stand) {
        let at = |days: i64| NOW - days * DAY;
        s.sql(&format!(
            "INSERT INTO delivery_probes (user_id, from_account, to_account, message_id, sent_at, verdict) VALUES
                ({{derek}}, {{box}}, {{box}}, 'p1', {d3}, 'inbox'), ({{derek}}, {{box}}, {{box}}, 'p2', {d3} + 3600, 'spam'),
                ({{derek}}, {{box}}, {{box}}, 'p3', {d2}, 'missing'), ({{derek}}, {{box}}, {{box}}, 'p4', {d2}, 'other'),
                -- The email's fate is not known yet.
                ({{derek}}, {{box}}, {{box}}, 'p5', {d2}, ''),
                ({{olga}}, {{other}}, {{other}}, 'p6', {d2}, 'inbox');
             INSERT INTO dmarc_rows (account_id, domain, begin_at, end_at, source_ip, count, dkim, spf) VALUES
                -- One of the two checks matched: the email passed.
                ({{box}}, 'fornax.test', {d4}, {d3}, '192.0.2.1', 10, 'pass', 'fail'),
                ({{box}}, 'fornax.test', {d4}, {d3}, '192.0.2.2', 2, 'fail', 'fail'),
                ({{other}}, 'other.test', {d4}, {d3}, '192.0.2.3', 5, 'pass', 'pass');
             INSERT INTO warmup_log (from_account, to_account, token, sent_at, handled_at, was_spam) VALUES
                ({{box}}, {{box}}, 'w1', {d3}, {d3}, 0), ({{box}}, {{box}}, 'w2', {d3}, {d3}, 1),
                -- A warm-up email is still on its way.
                ({{box}}, {{box}}, 'w3', {d1}, NULL, 0),
                ({{other}}, {{other}}, 'w4', {d3}, {d3}, 1);
             INSERT INTO api_keys (id, user_id, name, prefix, digest, account_id, created_at) VALUES
                (1, {{derek}}, 'fornax site', 'mr_a', 'x', {{box}}, 0), (2, {{olga}}, 'Foreign', 'mr_b', 'y', {{other}}, 0);
             INSERT INTO api_sends (key_id, user_id, account_id, to_addr, queued_at, sent_at, failed, bounced_at) VALUES
                (1, {{derek}}, {{box}}, 'u1@gmail.com', {d2}, {d2}, NULL, NULL),
                (1, {{derek}}, {{box}}, 'u2@gmail.com', {d2}, {d2}, NULL, {d2} + 3600),
                (1, {{derek}}, {{box}}, 'u3@x.test', {d1}, NULL, 'no mailbox', NULL),
                -- The key was revoked, but its email stayed.
                (9, {{derek}}, {{box}}, 'u4@x.test', {d1}, {d1}, NULL, NULL),
                (2, {{olga}}, {{other}}, 'z@x.test', {d1}, {d1}, NULL, NULL);",
            d1 = at(1),
            d2 = at(2),
            d3 = at(3),
            d4 = at(4),
        ));
    }

    #[test]
    fn deliverability_and_site_emails() {
        let s = stand();
        seed_delivery(&s);

        assert_eq!(
            s.store.probes_by_day(s.derek, span()).unwrap(),
            vec![ProbeDay { day: day(3), inbox: 1, spam: 1, other: 0 }, ProbeDay { day: day(2), inbox: 0, spam: 0, other: 2 }]
        );
        assert_eq!(s.store.probes_by_day(s.olga, span()).unwrap(), vec![ProbeDay { day: day(2), inbox: 1, spam: 0, other: 0 }]);
        assert_eq!(s.store.dmarc_by_day(s.derek, span()).unwrap(), (vec![(day(3), 10)], vec![(day(3), 2)]));
        assert_eq!(s.store.dmarc_by_day(s.olga, span()).unwrap(), (vec![(day(3), 5)], vec![]));
        assert_eq!((s.store.warmup_spam(s.derek, span()).unwrap(), s.store.warmup_spam(s.olga, span()).unwrap()), ((2, 1), (1, 1)));
        assert_eq!(s.store.warmup_spam(s.derek, span().before()).unwrap(), (0, 0));

        let (asked, bounced) = s.store.site_flow(s.derek, span()).unwrap();
        assert_eq!((asked, bounced), (vec![(day(2), 2), (day(1), 2)], vec![(day(2), 1)]));
        assert_eq!(
            s.store.site_keys(s.derek, span()).unwrap(),
            vec![
                KeyFlow { name: "fornax site".into(), asked: 3, sent: 2, failed: 1, bounced: 1 },
                KeyFlow { name: String::new(), asked: 1, sent: 1, failed: 0, bounced: 0 },
            ]
        );
        assert!(s.store.site_keys(s.derek, span().before()).unwrap().is_empty());
        assert_eq!((s.store.site_keys_count(s.derek).unwrap(), s.store.site_keys_count(999).unwrap()), (1, 0));
    }

    #[test]
    fn bulk_mail_is_made_of_campaigns_issues_and_sites() {
        let s = stand();
        seed_outreach(&s);
        seed_mailings(&s);
        seed_delivery(&s);
        let total = |days: &ByDay| days.iter().map(|(_, count)| count).sum::<i64>();

        let (sent, bounced, complained) = s.store.bulk_flow(s.derek, span()).unwrap();
        // Six campaign emails, five issue emails, three site emails.
        assert_eq!(total(&sent), 14);
        assert_eq!(sent, vec![(day(10), 2), (day(9), 1), (day(8), 5), (day(5), 1), (day(3), 1), (day(2), 3), (day(1), 1)]);
        assert_eq!(bounced, vec![(day(9), 1), (day(8), 1), (day(2), 1)]);
        assert_eq!(complained, vec![(day(2), 1)]);
        assert_eq!(total(&s.store.bulk_flow(s.derek, span().before()).unwrap().0), 1);
        assert_eq!(total(&s.store.bulk_flow(s.olga, span()).unwrap().0), 3);

        let mut domains = s.store.bulk_domains(s.derek, span()).unwrap();
        domains.sort();
        assert_eq!(
            domains,
            vec![
                ("firm.test".to_string(), 1, 0, 0),
                ("gmail.com".to_string(), 5, 2, 0),
                ("outlook.com".to_string(), 1, 0, 0),
                ("site.test".to_string(), 1, 1, 0),
                ("x.test".to_string(), 5, 0, 1),
                ("yandex.ru".to_string(), 1, 0, 0),
            ]
        );
    }

    #[test]
    fn the_team_counts_shared_mailbox_requests_and_who_answered_them() {
        let s = stand();
        let at = |days: i64| NOW - days * DAY;
        // Only the owner has access to the mailbox: that is not a team.
        s.letter(s.inbox, "tom@becker.test", "Tom", at(3), "people", 1);
        assert!(s.store.team_boxes(s.derek).unwrap().is_empty() && s.store.team_requests(s.derek, span()).unwrap().is_empty());
        assert!(s.store.team_members(s.derek).unwrap().is_empty());

        // Olga was let in: the mailbox became shared for both; her own did not become shared.
        s.store.grant_access(s.mailbox, s.olga, "work").unwrap();
        let shared = vec![(s.mailbox, "info@fornax.test".to_string())];
        assert_eq!((s.store.team_boxes(s.derek).unwrap(), s.store.team_boxes(s.olga).unwrap()), (shared.clone(), shared));
        assert_eq!(s.store.team_members(s.olga).unwrap(), vec![Member { id: s.derek, name: "derek".into() }, Member { id: s.olga, name: "olga".into() }]);

        // The send queue remembers who wrote an email from a shared mailbox.
        let wrote = |user: i64, number: &str, when: i64, kind: &str| {
            s.sql(&format!(
                "INSERT INTO outbox (user_id, account_id, raw, message_id, send_at, status, created_at, kind)
                 VALUES ({user}, {{box}}, x'00', '{number}', {when}, 'sent', {when}, '{kind}');"
            ));
        };
        // Derek answered the first request forty minutes later.
        let first = s.letter(s.sent, "info@fornax.test", "", at(3) + 2400, "people", 1);
        wrote(s.derek, &first, at(3) + 2400, "");
        // Then Olga wrote into the same conversation, but he was first.
        let later = s.letter(s.sent, "info@fornax.test", "", at(3) + 9000, "people", 1);
        wrote(s.olga, &later, at(3) + 9000, "");
        // Olga answered the second two hours later.
        s.letter(s.inbox, "anna@studio.test", "Anna", at(2), "people", 2);
        let second = s.letter(s.sent, "info@fornax.test", "", at(2) + 2 * HOUR, "people", 2);
        wrote(s.olga, &second, at(2) + 2 * HOUR, "");
        // The third was answered by another program: the email in "Sent" exists, the author does not.
        s.letter(s.inbox, "kevin@shop.test", "Kevin", at(2) + HOUR, "people", 3);
        s.letter(s.sent, "info@fornax.test", "", at(2) + 4 * HOUR, "people", 3);
        // The fourth is waiting. A newsletter does not count as a request, an email from the previous period goes to its own period.
        s.letter(s.inbox, "ivan@law.test", "Ivan", at(1), "people", 4);
        s.letter(s.inbox, "digest@media.test", "Digest", at(1), "news", 5);
        s.letter(s.inbox, "old@client.test", "Old", at(40), "people", 6);
        // An email to Olga's personal mailbox is not a team request, and the reply to it does not count.
        s.letter(s.other_inbox, "tom@becker.test", "Tom", at(1), "people", 7);
        // A site email from a shared mailbox is not "wrote".
        wrote(s.derek, "<site@test>", at(1), "api");
        wrote(s.derek, "<old@test>", at(40), "");

        let requests = s.store.team_requests(s.derek, span()).unwrap();
        assert_eq!(
            requests,
            vec![
                Request { account_id: s.mailbox, at: at(1), wait: None, by: 0 },
                Request { account_id: s.mailbox, at: at(2) + HOUR, wait: Some(3 * HOUR), by: 0 },
                Request { account_id: s.mailbox, at: at(2), wait: Some(2 * HOUR), by: s.olga },
                Request { account_id: s.mailbox, at: at(3), wait: Some(2400), by: s.derek },
            ]
        );
        // Olga has access to the same mailbox and sees the same numbers.
        assert_eq!(s.store.team_requests(s.olga, span()).unwrap(), requests);
        assert_eq!(s.store.team_requests(s.derek, span().before()).unwrap(), vec![Request { account_id: s.mailbox, at: at(40), wait: None, by: 0 }]);

        assert_eq!(s.store.team_wrote(s.derek, span()).unwrap(), vec![(s.derek, 1), (s.olga, 2)]);
        assert_eq!(s.store.team_wrote(s.derek, span().before()).unwrap(), vec![(s.derek, 1)]);

        // Who has what now and who left how many notes.
        s.sql(&format!(
            "INSERT INTO assignments (account_id, anchor, user_id, by_user, created_at) VALUES
                ({{box}}, '<a1@test>', {{derek}}, {{derek}}, {d1}), ({{box}}, '<a2@test>', {{derek}}, {{olga}}, {d1}), ({{box}}, '<a3@test>', {{olga}}, {{derek}}, {d1}),
                ({{other}}, '<a4@test>', {{olga}}, {{olga}}, {d1});
             INSERT INTO comments (account_id, anchor, user_id, author, body, created_at) VALUES
                ({{box}}, '<a1@test>', {{olga}}, 'olga', 'will call back', {d1}), ({{box}}, '<a1@test>', {{olga}}, 'olga', 'done', {d1}),
                ({{box}}, '<a1@test>', {{derek}}, 'derek', 'long ago', {d40}),
                -- The note's author has been removed since: what was said stayed, but there is nobody to count it for.
                ({{box}}, '<a2@test>', 0, 'former', 'a note', {d1}),
                ({{other}}, '<a4@test>', {{olga}}, 'olga', 'own', {d1});",
            d1 = at(1),
            d40 = at(40),
        ));
        assert_eq!(s.store.team_load(s.olga).unwrap(), vec![(s.derek, 2), (s.olga, 1)]);
        assert_eq!(s.store.team_notes(s.derek, span()).unwrap(), vec![(s.olga, 2)]);
        assert_eq!(s.store.team_notes(s.derek, span().before()).unwrap(), vec![(s.derek, 1)]);

        // Access was revoked: Olga no longer has the shared mailbox and does not see its numbers.
        s.store.with_conn(|conn| Ok(conn.execute("DELETE FROM account_access WHERE account_id = ?1 AND user_id = ?2", params![s.mailbox, s.olga])?)).unwrap();
        assert!(s.store.team_boxes(s.olga).unwrap().is_empty() && s.store.team_requests(s.olga, span()).unwrap().is_empty());
        assert!(s.store.team_load(s.olga).unwrap().is_empty() && s.store.team_wrote(s.olga, span()).unwrap().is_empty());
    }

    #[test]
    fn assistant_spending_accumulates_by_task_and_model() {
        let s = stand();
        let now = chrono::Utc::now().timestamp();
        let around = Span { from: now - DAY, to: now + DAY, shift: 0 };
        assert!(!s.store.assist_any(s.derek).unwrap());
        assert!(s.store.assist_use(s.derek, around, None).unwrap().is_empty());

        // Three summaries with one model, a hint with another; one summary was refused by the service.
        s.store.note_assist(s.derek, "brief", "big", true, 800, 90).unwrap();
        s.store.note_assist(s.derek, "brief", "big", true, 400, 60).unwrap();
        s.store.note_assist(s.derek, "brief", " big ", false, 0, 0).unwrap();
        s.store.note_assist(s.derek, "next", "small", true, 120, 9).unwrap();
        // Each has their own count; a minus in spending is garbage, not a refund.
        s.store.note_assist(s.olga, "write", "big", true, 5000, -7).unwrap();

        assert!(s.store.assist_any(s.derek).unwrap() && !s.store.assist_any(999).unwrap());
        let all = s.store.assist_use(s.derek, around, None).unwrap();
        assert_eq!(all, vec![AssistUse { name: String::new(), calls: 4, failed: 1, tokens_in: 1320, tokens_out: 159 }]);
        assert_eq!(
            s.store.assist_use(s.derek, around, Some("what")).unwrap(),
            vec![
                AssistUse { name: "brief".into(), calls: 3, failed: 1, tokens_in: 1200, tokens_out: 150 },
                AssistUse { name: "next".into(), calls: 1, failed: 0, tokens_in: 120, tokens_out: 9 },
            ]
        );
        assert_eq!(
            s.store.assist_use(s.derek, around, Some("model")).unwrap().iter().map(|used| (used.name.as_str(), used.calls)).collect::<Vec<_>>(),
            vec![("big", 3), ("small", 1)]
        );
        // A foreign column name does not get into the query: it is the same total in one row.
        assert_eq!(s.store.assist_use(s.derek, around, Some("user_id; DROP TABLE users")).unwrap(), all);
        assert_eq!(s.store.assist_use(s.olga, around, None).unwrap()[0], AssistUse { name: String::new(), calls: 1, failed: 0, tokens_in: 5000, tokens_out: 0 });

        // By day, in the person's zone: a request at 22:30 UTC is already tomorrow in Moscow.
        s.sql(&format!(
            "DELETE FROM assist_usage;
             INSERT INTO assist_usage (user_id, hour, what, model, calls, failed, tokens_in, tokens_out) VALUES
                ({{derek}}, {late}, 'brief', 'big', 2, 1, 10, 1), ({{derek}}, {noon}, 'brief', 'big', 5, 0, 50, 5),
                ({{derek}}, {old}, 'brief', 'big', 7, 0, 70, 7), ({{olga}}, {noon}, 'brief', 'big', 9, 9, 9, 9);",
            late = NOW - 2 * DAY + 22 * HOUR,
            noon = NOW - 2 * DAY + 12 * HOUR,
            old = NOW - 40 * DAY,
        ));
        assert_eq!(s.store.assist_flow(s.derek, span()).unwrap(), (vec![(day(2), 7)], vec![(day(2), 1)]));
        let moscow = Span { from: NOW - 30 * DAY - 3 * HOUR, to: NOW - 3 * HOUR, shift: 3 * HOUR };
        assert_eq!(s.store.assist_flow(s.derek, moscow).unwrap(), (vec![(day(2), 5), (day(1), 2)], vec![(day(1), 1)]));
        assert_eq!(s.store.assist_use(s.derek, span().before(), None).unwrap()[0].calls, 7);
    }

    #[test]
    fn deals_and_funnels_are_counted_by_ones_own_campaigns() {
        let s = stand();
        let at = |days: i64| NOW - days * DAY;
        s.sql(&format!(
            "INSERT INTO campaigns (id, user_id, name, kind, goal, stages, currency, created_at) VALUES
                (1, {{derek}}, 'Sales', 'plain', 'sales', '[\"Interest\",\"Meeting\",\"Deal\"]', '₽', 0),
                (2, {{derek}}, 'Correspondence', 'plain', '', '[]', '', 0),
                (3, {{olga}}, 'Foreign', 'plain', 'sales', '[\"Interest\",\"Deal\"]', '$', 0);
             INSERT INTO prospects (id, campaign_id, domain, email, status, why, stage, value, reply_at, closed_at, created_at) VALUES
                -- Two in progress: at the first and at the second stage.
                (1, 1, 'a.test', 'a@a.test', 'replied', '',       1, 50000,  {d5}, NULL, {old}),
                (2, 1, 'b.test', 'b@b.test', 'replied', '',       2, 0,      {d5}, NULL, {old}),
                -- Won three days ago; one more in the previous period.
                (3, 1, 'c.test', 'c@c.test', 'agreed',  '',       3, 120000, {d9}, {d3}, {old}),
                (4, 1, 'd.test', 'd@d.test', 'agreed',  '',       3, 80000,  {d40}, {d35}, {old}),
                -- Lost at the second stage: replied, and then 'too expensive'.
                (5, 1, 'e.test', 'e@e.test', 'lost',    'price',  2, 30000,  {d9}, {d2}, {old}),
                -- Silent until the end of the chain: was not a deal.
                (6, 1, 'f.test', 'f@f.test', 'lost',    'silent', 0, 0,      NULL, {d2}, {old}),
                -- A campaign without stages: 'agreed' is a win too.
                (7, 2, 'g.test', 'g@g.test', 'agreed',  '',       0, 0,      {d9}, {d1}, {old}),
                (8, 3, 'h.test', 'h@h.test', 'agreed',  '',       2, 999,    {d9}, {d1}, {old});",
            old = at(60),
            d1 = at(1),
            d2 = at(2),
            d3 = at(3),
            d5 = at(5),
            d9 = at(9),
            d35 = at(35),
            d40 = at(40),
        ));

        let deals = s.store.outreach_deals(s.derek, span()).unwrap();
        assert_eq!(
            deals,
            vec![
                Deal { campaign_id: 1, won: true, value: 120_000 },
                Deal { campaign_id: 1, won: false, value: 30_000 },
                Deal { campaign_id: 2, won: true, value: 0 },
            ]
        );
        assert_eq!(s.store.outreach_deals(s.derek, span().before()).unwrap(), vec![Deal { campaign_id: 1, won: true, value: 80_000 }]);
        assert_eq!(s.store.outreach_deals(s.olga, span()).unwrap(), vec![Deal { campaign_id: 3, won: true, value: 999 }]);

        // The funnel now, regardless of the period: the lost and the silent do not go into it.
        assert_eq!(
            s.store.outreach_stages(s.derek).unwrap(),
            vec![
                StageNow { campaign_id: 1, stage: 1, count: 1, sum: 50_000 },
                StageNow { campaign_id: 1, stage: 2, count: 1, sum: 0 },
                StageNow { campaign_id: 1, stage: 3, count: 2, sum: 200_000 },
            ]
        );
        assert_eq!(s.store.outreach_stages(s.olga).unwrap(), vec![StageNow { campaign_id: 3, stage: 2, count: 1, sum: 999 }]);

        let names = s.store.campaign_names(s.derek).unwrap();
        assert_eq!((names[0].stages.clone(), names[0].currency.as_str(), names[1].stages.len()), (vec!["Interest".to_string(), "Meeting".into(), "Deal".into()], "₽", 0));

        // "Why it stopped" puts a recipient on the day the conversation ended.
        assert_eq!(s.store.outreach_lost(s.derek, span()).unwrap(), vec![("price".to_string(), 1), ("silent".to_string(), 1)]);
        assert!(s.store.outreach_lost(s.derek, span().before()).unwrap().is_empty());
    }
}
