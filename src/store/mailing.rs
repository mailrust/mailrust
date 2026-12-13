// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Mailings: lists, subscribers, issues, deliveries, email images.
//!
//! The main thing stored here is consent. A subscriber has five states, and
//! the transitions between them are not symmetric: the owner can put an address into a list
//! too, but only the person who left can bring themselves back. So "add
//! a subscriber" has two different doors here: `import_subscriber`, the owner
//! imports a list, and `join`, a person subscribes themselves.

use anyhow::Result;
use rusqlite::types::Value;
use rusqlite::{OptionalExtension, params, params_from_iter};

use super::Store;
use crate::mailing::Segment;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// How many times we try to hand an email to the server before recording it
/// as not sent.
pub const MAX_ATTEMPTS: i64 = 4;

/// How many confirmation emails can be sent to one address in total.
pub const MAX_CONFIRMS: i64 = 5;

/// How many emails a list chain can have.
pub const MAX_SERIES: i64 = 12;

/// A chain email's pace until the person names another. The list form accepts
/// as many subscriptions per hour: in ordinary life an email does not wait,
/// while for those imported at once it leaves gradually.
pub const SERIES_PER_HOUR: i64 = 600;

// ── What is stored ──────────────────────────────────────────────────────

/// A mailing list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub account_id: Option<i64>,
    pub from_name: String,
    pub reply_to: String,
    pub footer: String,
    pub confirm: bool,
    pub lang: String,
    pub key: String,
    pub open: bool,
    pub accent: String,
    pub logo_url: String,
    pub after_url: String,
    pub created_at: i64,
    /// Whether the email chain runs: a new subscriber gets its emails by themselves.
    pub series: bool,
    /// Why the chain stopped by itself; empty means it runs or was turned off by a person.
    pub series_why: String,
    /// When the chain was last turned on.
    pub series_at: i64,
}

/// List settings as the form sends them.
#[derive(Debug, Clone, Default)]
pub struct ListEdit {
    pub name: String,
    pub account_id: Option<i64>,
    pub from_name: String,
    pub reply_to: String,
    pub footer: String,
    pub confirm: bool,
    pub lang: String,
    pub open: bool,
    pub accent: String,
    pub logo_url: String,
    pub after_url: String,
}

const LIST: &str = "id, user_id, name, account_id, from_name, reply_to, footer, confirm, lang, key, open,
    accent, logo_url, after_url, created_at, series, series_why, series_at";

fn row_to_list(row: &rusqlite::Row<'_>) -> rusqlite::Result<List> {
    Ok(List {
        id: row.get(0)?,
        user_id: row.get(1)?,
        name: row.get(2)?,
        account_id: row.get(3)?,
        from_name: row.get(4)?,
        reply_to: row.get(5)?,
        footer: row.get(6)?,
        confirm: row.get(7)?,
        lang: row.get(8)?,
        key: row.get(9)?,
        open: row.get(10)?,
        accent: row.get(11)?,
        logo_url: row.get(12)?,
        after_url: row.get(13)?,
        created_at: row.get(14)?,
        series: row.get(15)?,
        series_why: row.get(16)?,
        series_at: row.get(17)?,
    })
}

/// A subscriber.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscriber {
    pub id: i64,
    pub list_id: i64,
    pub email: String,
    pub name: String,
    /// Custom fields as a JSON object, as they lie in the database.
    pub fields: String,
    /// Tags as a string with spaces at the edges, as they lie in the database.
    pub tags: String,
    pub status: String,
    pub source: String,
    pub token: String,
    pub soft_bounces: i64,
    pub created_at: i64,
    pub confirmed_at: Option<i64>,
    pub left_at: Option<i64>,
    pub seen_at: Option<i64>,
    pub confirm_sent_at: Option<i64>,
    pub confirm_count: i64,
}

impl Subscriber {
    pub fn fields(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str(&self.fields).unwrap_or_default()
    }

    pub fn tags(&self) -> Vec<String> {
        self.tags.split_whitespace().map(str::to_string).collect()
    }
}

const SUBSCRIBER: &str = "s.id, s.list_id, s.email, s.name, s.fields, s.tags, s.status, s.source, s.token,
    s.soft_bounces, s.created_at, s.confirmed_at, s.left_at, s.seen_at, s.confirm_sent_at, s.confirm_count";

fn row_to_subscriber(row: &rusqlite::Row<'_>) -> rusqlite::Result<Subscriber> {
    Ok(Subscriber {
        id: row.get(0)?,
        list_id: row.get(1)?,
        email: row.get(2)?,
        name: row.get(3)?,
        fields: row.get(4)?,
        tags: row.get(5)?,
        status: row.get(6)?,
        source: row.get(7)?,
        token: row.get(8)?,
        soft_bounces: row.get(9)?,
        created_at: row.get(10)?,
        confirmed_at: row.get(11)?,
        left_at: row.get(12)?,
        seen_at: row.get(13)?,
        confirm_sent_at: row.get(14)?,
        confirm_count: row.get(15)?,
    })
}

/// Whom a list is being filled with.
#[derive(Debug, Clone, Default)]
pub struct NewSubscriber {
    pub email: String,
    pub name: String,
    pub fields: serde_json::Map<String, serde_json::Value>,
    pub tags: Vec<String>,
    pub ip: String,
}

/// How the list owner's import of one address ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Imported {
    New(i64),
    /// The address was in the list; the name, fields or tags were supplemented.
    Updated(i64),
    Same(i64),
    /// Unsubscribed, bounced or complained: an import does not raise such people.
    Gone,
    /// On the owner's stop list.
    Stopped,
    /// Does not look like an address.
    Bad,
}

/// How the person's own subscription ended, from the form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Joined {
    /// A new subscriber: waiting for confirmation or already subscribed.
    New(Subscriber),
    /// Already left their address and has not confirmed yet.
    Pending(Subscriber),
    /// Already subscribed: nothing to do.
    Active,
    /// Left and came back on their own.
    Back(Subscriber),
    /// This address must not be written to: the owner's stop list or a complaint.
    Stopped,
}

/// An issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub id: i64,
    pub list_id: i64,
    pub subject: String,
    pub preheader: String,
    pub blocks: String,
    pub html: String,
    /// What the email is made of: `blocks` or `html`.
    pub mode: String,
    pub status: String,
    pub segment: String,
    pub send_at: Option<i64>,
    pub per_hour: i64,
    pub track_opens: bool,
    pub track_clicks: bool,
    pub total: i64,
    pub paused_why: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// The email's place in the list chain; zero means an ordinary issue.
    pub step: i64,
    /// A chain email: how many hours after the previous one (the first, after
    /// subscribing).
    pub delay_hours: i64,
}

impl Issue {
    pub fn segment(&self) -> Segment {
        Segment::parse(&self.segment)
    }

    /// The email can be edited: a draft has gone to nobody, and a chain email
    /// is always editable: the edit affects those it has not gone to yet.
    pub fn editable(&self) -> bool {
        matches!(self.status.as_str(), "draft" | "auto")
    }

    /// A chain email, not an issue.
    pub fn in_series(&self) -> bool {
        self.step > 0
    }

    /// The email is custom markup, not blocks.
    pub fn own_markup(&self) -> bool {
        self.mode == "html" && !self.html.trim().is_empty()
    }
}

/// What a person edits in an issue.
#[derive(Debug, Clone, Default)]
pub struct IssueEdit {
    pub subject: String,
    pub preheader: String,
    pub blocks: String,
    pub html: String,
    pub mode: String,
    pub segment: String,
    pub per_hour: i64,
    pub track_opens: bool,
    pub track_clicks: bool,
    pub delay_hours: i64,
}

const ISSUE: &str = "i.id, i.list_id, i.subject, i.preheader, i.blocks, i.html, i.status, i.segment, i.send_at,
    i.per_hour, i.track_opens, i.track_clicks, i.total, i.paused_why, i.created_at, i.started_at, i.finished_at,
    i.mode, i.step, i.delay_hours";

fn row_to_issue(row: &rusqlite::Row<'_>) -> rusqlite::Result<Issue> {
    Ok(Issue {
        id: row.get(0)?,
        list_id: row.get(1)?,
        subject: row.get(2)?,
        preheader: row.get(3)?,
        blocks: row.get(4)?,
        html: row.get(5)?,
        status: row.get(6)?,
        segment: row.get(7)?,
        send_at: row.get(8)?,
        per_hour: row.get(9)?,
        track_opens: row.get(10)?,
        track_clicks: row.get(11)?,
        total: row.get(12)?,
        paused_why: row.get(13)?,
        created_at: row.get(14)?,
        started_at: row.get(15)?,
        finished_at: row.get(16)?,
        mode: row.get(17)?,
        step: row.get(18)?,
        delay_hours: row.get(19)?,
    })
}

/// An issue email to one subscriber.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub id: i64,
    pub issue_id: i64,
    pub subscriber_id: i64,
    pub token: String,
    pub message_id: String,
    pub account_id: i64,
    pub to_addr: String,
    pub sent_at: Option<i64>,
    pub failed: Option<String>,
    pub attempts: i64,
    pub bounce: String,
    pub left_at: Option<i64>,
}

const DELIVERY: &str = "d.id, d.issue_id, d.subscriber_id, d.token, d.message_id, d.account_id, d.to_addr,
    d.sent_at, d.failed, d.attempts, d.bounce, d.left_at";

fn row_to_delivery(row: &rusqlite::Row<'_>) -> rusqlite::Result<Delivery> {
    Ok(Delivery {
        id: row.get(0)?,
        issue_id: row.get(1)?,
        subscriber_id: row.get(2)?,
        token: row.get(3)?,
        message_id: row.get(4)?,
        account_id: row.get(5)?,
        to_addr: row.get(6)?,
        sent_at: row.get(7)?,
        failed: row.get(8)?,
        attempts: row.get(9)?,
        bounce: row.get(10)?,
        left_at: row.get(11)?,
    })
}

/// An issue's count: how many emails and what became of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IssueStats {
    /// Emails assembled: sent and not.
    pub queued: i64,
    pub sent: i64,
    pub failed: i64,
    pub bounced: i64,
    /// Of the bounced, those the server rejected at once, at handover:
    /// they are not among the sent.
    pub refused: i64,
    pub opened: i64,
    pub clicked: i64,
    pub left: i64,
    pub complained: i64,
}

/// A list's count: how many people it has and in what state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListStats {
    pub active: i64,
    pub pending: i64,
    pub unsubscribed: i64,
    pub bounced: i64,
    pub complained: i64,
    /// Came and left over the last thirty days.
    pub joined: i64,
    pub left: i64,
}

impl ListStats {
    pub fn total(&self) -> i64 {
        self.active + self.pending + self.unsubscribed + self.bounced + self.complained
    }
}

/// An issue link and how many clicked it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkStat {
    pub n: i64,
    pub url: String,
    /// How many people clicked at least once.
    pub people: i64,
    pub clicks: i64,
}

/// An image for emails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub id: i64,
    pub user_id: i64,
    pub token: String,
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub path: String,
    pub created_at: i64,
}

fn row_to_media(row: &rusqlite::Row<'_>) -> rusqlite::Result<Media> {
    Ok(Media {
        id: row.get(0)?,
        user_id: row.get(1)?,
        token: row.get(2)?,
        name: row.get(3)?,
        mime: row.get(4)?,
        size: row.get(5)?,
        path: row.get(6)?,
        created_at: row.get(7)?,
    })
}

/// An address in the form it lies in the list. `None` means not an address.
pub fn clean_email(raw: &str) -> Option<String> {
    let email = raw.trim().trim_matches(['<', '>', ',', ';', '"', '\'']).to_lowercase();
    matches!(crate::verify::shape(&email), crate::verify::Verdict::Good | crate::verify::Verdict::Disposable | crate::verify::Verdict::Typo(_))
        .then_some(email)
}

/// The subscriber filter condition for an issue, as a query piece and values
/// for it. Tags are searched by exact occurrence (`instr`), not by a pattern: a tag
/// is a person's word, and a percent sign in it must not be a pattern.
fn segment_clause(segment: &Segment, at: i64) -> (String, Vec<Value>) {
    let mut sql = String::new();
    let mut values: Vec<Value> = Vec::new();

    let tags: Vec<&String> = segment.tags.iter().filter(|tag| !tag.trim().is_empty()).collect();
    if !tags.is_empty() {
        let any: Vec<&str> = tags.iter().map(|_| "instr(s.tags, ?) > 0").collect();
        sql.push_str(&format!(" AND ({})", any.join(" OR ")));
        for tag in tags {
            values.push(Value::Text(format!(" {} ", tag.trim().to_lowercase())));
        }
    }
    if segment.active_days > 0 {
        sql.push_str(" AND s.seen_at >= ?");
        values.push(Value::Integer(at - segment.active_days * 86400));
    }
    if segment.quiet_days > 0 {
        // Silent means opened nothing during the period. Someone who subscribed after
        // the start of the period is not silent: they had nothing to open yet.
        sql.push_str(" AND coalesce(s.seen_at, 0) < ? AND coalesce(s.confirmed_at, s.created_at) < ?");
        let edge = at - segment.quiet_days * 86400;
        values.push(Value::Integer(edge));
        values.push(Value::Integer(edge));
    }
    (sql, values)
}

/// The subscriber filter on screen: state, search word, tag.
fn subscriber_filter(show: &str) -> &'static str {
    match show {
        "active" => " AND s.status = 'active'",
        "pending" => " AND s.status = 'pending'",
        "unsubscribed" => " AND s.status = 'unsubscribed'",
        "bounced" => " AND s.status = 'bounced'",
        "complained" => " AND s.status = 'complained'",
        "gone" => " AND s.status IN ('unsubscribed', 'bounced', 'complained')",
        _ => "",
    }
}

impl Store {
    // ── Lists ───────────────────────────────────────────────────────────

    pub fn create_list(&self, user_id: i64, name: &str, account_id: Option<i64>, lang: &str) -> Result<i64> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_list_name"));
        let key: String = super::outreach::new_token()?.chars().take(20).collect();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO lists (user_id, name, account_id, lang, key, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
                params![user_id, name, account_id, lang, key, now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// A person's lists, newest on top.
    pub fn lists_of(&self, user_id: i64) -> Result<Vec<List>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {LIST} FROM lists WHERE user_id = ?1 ORDER BY created_at DESC, id DESC"))?;
            let rows = stmt.query_map(params![user_id], row_to_list)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A list, only for its owner.
    pub fn list_of(&self, user_id: i64, id: i64) -> Result<Option<List>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {LIST} FROM lists WHERE id = ?1 AND user_id = ?2"),
                    params![id, user_id],
                    row_to_list,
                )
                .optional()?)
        })
    }

    /// A list by id, for background work: it knows whose it is itself.
    pub fn mailing_list(&self, id: i64) -> Result<Option<List>> {
        self.with_conn(|conn| {
            Ok(conn.query_row(&format!("SELECT {LIST} FROM lists WHERE id = ?1"), params![id], row_to_list).optional()?)
        })
    }

    /// A list by the token from the subscribe form address.
    pub fn list_by_key(&self, key: &str) -> Result<Option<List>> {
        self.with_conn(|conn| {
            Ok(conn.query_row(&format!("SELECT {LIST} FROM lists WHERE key = ?1"), params![key], row_to_list).optional()?)
        })
    }

    pub fn update_list(&self, user_id: i64, id: i64, edit: &ListEdit) -> Result<()> {
        let name = edit.name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_list_name"));
        let lang = if crate::i18n::available().iter().any(|(code, _)| *code == edit.lang) { edit.lang.as_str() } else { crate::i18n::FALLBACK };
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE lists SET name = ?3, account_id = ?4, from_name = ?5, reply_to = ?6, footer = ?7, confirm = ?8,
                        lang = ?9, open = ?10, accent = ?11, logo_url = ?12, after_url = ?13
                 WHERE id = ?1 AND user_id = ?2",
                params![
                    id,
                    user_id,
                    name,
                    edit.account_id,
                    edit.from_name.trim(),
                    edit.reply_to.trim(),
                    edit.footer.trim(),
                    edit.confirm,
                    lang,
                    edit.open,
                    edit.accent.trim(),
                    edit.logo_url.trim(),
                    edit.after_url.trim(),
                ],
            )?;
            Ok(())
        })
    }

    /// Deletes a list with everything in it: subscribers, issues, counts.
    pub fn delete_list(&self, user_id: i64, id: i64) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM lists WHERE id = ?1 AND user_id = ?2", params![id, user_id])? > 0))
    }

    pub fn list_stats(&self, list_id: i64) -> Result<ListStats> {
        self.with_conn(|conn| {
            let mut stats = ListStats::default();
            let mut stmt = conn.prepare("SELECT status, count(*) FROM subscribers WHERE list_id = ?1 GROUP BY status")?;
            let rows = stmt.query_map(params![list_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
            for row in rows {
                let (status, count) = row?;
                match status.as_str() {
                    "active" => stats.active = count,
                    "pending" => stats.pending = count,
                    "unsubscribed" => stats.unsubscribed = count,
                    "bounced" => stats.bounced = count,
                    "complained" => stats.complained = count,
                    _ => {}
                }
            }
            let month = now() - 30 * 86400;
            (stats.joined, stats.left) = conn.query_row(
                "SELECT coalesce(sum(status = 'active' AND coalesce(confirmed_at, created_at) >= ?2), 0),
                        coalesce(sum(left_at >= ?2), 0)
                 FROM subscribers WHERE list_id = ?1",
                params![list_id, month],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok(stats)
        })
    }

    /// How many were on the list at the end of each of the last `days` days, oldest
    /// first, the last point being now. On the list means confirmed and not yet
    /// gone: whoever left later still counts on the days they were there, so the
    /// line shows the real road and not today's people drawn backwards.
    pub fn list_growth(&self, list_id: i64, days: i64) -> Result<Vec<i64>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "WITH RECURSIVE d(i, t) AS (SELECT 0, ?2 UNION ALL SELECT i + 1, t + 86400 FROM d WHERE i < ?3)
                 SELECT (SELECT count(*) FROM subscribers s
                          WHERE s.list_id = ?1 AND s.status != 'pending'
                            AND coalesce(s.confirmed_at, s.created_at) <= d.t
                            AND (s.left_at IS NULL OR s.left_at > d.t))
                 FROM d ORDER BY d.i",
            )?;
            let rows = stmt.query_map(params![list_id, now() - days * 86400, days], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
        })
    }

    // ── Subscribers ─────────────────────────────────────────────────────

    fn subscriber_by_email(conn: &rusqlite::Connection, list_id: i64, email: &str) -> Result<Option<Subscriber>> {
        Ok(conn
            .query_row(
                &format!("SELECT {SUBSCRIBER} FROM subscribers s WHERE s.list_id = ?1 AND s.email = ?2"),
                params![list_id, email],
                row_to_subscriber,
            )
            .optional()?)
    }

    /// The owner puts an address into a list: by import or by hand. It becomes
    /// subscribed at once: whoever imports is responsible for consent. Someone who left
    /// is not brought back by an import.
    pub fn import_subscriber(&self, list: &List, new: &NewSubscriber, source: &str) -> Result<Imported> {
        let Some(email) = clean_email(&new.email) else {
            return Ok(Imported::Bad);
        };
        if self.suppressed(list.user_id, &email)?.is_some() {
            return Ok(Imported::Stopped);
        }
        let token = super::outreach::new_token()?;

        self.with_conn(|conn| {
            let Some(known) = Self::subscriber_by_email(conn, list.id, &email)? else {
                conn.execute(
                    "INSERT INTO subscribers (list_id, email, name, fields, tags, status, source, token, created_at)
                     VALUES (?1,?2,?3,?4,?5,'active',?6,?7,?8)",
                    params![
                        list.id,
                        email,
                        new.name.trim(),
                        serde_json::Value::Object(new.fields.clone()).to_string(),
                        crate::mailing::tags_stored(&new.tags),
                        source,
                        token,
                        now(),
                    ],
                )?;
                return Ok(Imported::New(conn.last_insert_rowid()));
            };

            if !matches!(known.status.as_str(), "active" | "pending") {
                return Ok(Imported::Gone);
            }

            // We supplement, not overwrite: a new file may lack a name
            // that the list already has.
            let name = if new.name.trim().is_empty() { known.name.clone() } else { new.name.trim().to_string() };
            let mut fields = known.fields();
            for (key, value) in &new.fields {
                fields.insert(key.clone(), value.clone());
            }
            let mut tags = known.tags();
            for tag in &new.tags {
                if !tags.contains(tag) {
                    tags.push(tag.clone());
                }
            }
            let fields = serde_json::Value::Object(fields).to_string();
            let tags = crate::mailing::tags_stored(&tags);
            if name == known.name && fields == known.fields && tags == known.tags {
                return Ok(Imported::Same(known.id));
            }
            conn.execute(
                "UPDATE subscribers SET name = ?2, fields = ?3, tags = ?4 WHERE id = ?1",
                params![known.id, name, fields, tags],
            )?;
            Ok(Imported::Updated(known.id))
        })
    }

    /// A person subscribes themselves, from the form. With a confirmed-subscription list
    /// they become pending, without it, subscribed at once.
    ///
    /// `source` is how they came: `form` by themselves, from the form; `api` means
    /// their own site passed them with a key.
    pub fn join(&self, list: &List, new: &NewSubscriber, source: &str) -> Result<Joined> {
        let Some(email) = clean_email(&new.email) else {
            anyhow::bail!(crate::i18n::told("told_bad_address"));
        };
        // One's own subscription cancels an unsubscribe from cold emails, but
        // later, when the person confirms the address. A bounce, a complaint and the owner's
        // ban it never cancels.
        let barred = self.suppressed(list.user_id, &email)?;
        if barred.as_deref().is_some_and(|reason| !matches!(reason, "unsubscribed" | "asked")) {
            return Ok(Joined::Stopped);
        }
        let token = super::outreach::new_token()?;
        let status = if list.confirm { "pending" } else { "active" };

        self.with_conn(|conn| {
            let Some(known) = Self::subscriber_by_email(conn, list.id, &email)? else {
                conn.execute(
                    "INSERT INTO subscribers (list_id, email, name, fields, tags, status, source, ip, token, created_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?10,?7,?8,?9)",
                    params![
                        list.id,
                        email,
                        new.name.trim(),
                        serde_json::Value::Object(new.fields.clone()).to_string(),
                        crate::mailing::tags_stored(&new.tags),
                        status,
                        new.ip,
                        token,
                        now(),
                        source,
                    ],
                )?;
                let id = conn.last_insert_rowid();
                let fresh = conn.query_row(
                    &format!("SELECT {SUBSCRIBER} FROM subscribers s WHERE s.id = ?1"),
                    params![id],
                    row_to_subscriber,
                )?;
                return Ok(Joined::New(fresh));
            };

            match known.status.as_str() {
                // A subscribed person's name is not changed by someone else's hand: the form is open
                // to everyone, and any address can be typed into it.
                "active" => Ok(Joined::Active),
                "pending" => {
                    if !new.name.trim().is_empty() {
                        conn.execute("UPDATE subscribers SET name = ?2 WHERE id = ?1", params![known.id, new.name.trim()])?;
                    }
                    Ok(Joined::Pending(known))
                }
                "complained" => Ok(Joined::Stopped),
                _ => {
                    conn.execute(
                        "UPDATE subscribers SET status = ?2, left_at = NULL, soft_bounces = 0, source = ?6, ip = ?3,
                                name = CASE WHEN ?4 != '' THEN ?4 ELSE name END,
                                confirmed_at = NULL, created_at = ?5
                         WHERE id = ?1",
                        params![known.id, status, new.ip, new.name.trim(), now(), source],
                    )?;
                    let back = conn.query_row(
                        &format!("SELECT {SUBSCRIBER} FROM subscribers s WHERE s.id = ?1"),
                        params![known.id],
                        row_to_subscriber,
                    )?;
                    Ok(Joined::Back(back))
                }
            }
        })
    }

    /// A subscriber confirms their address. The second value says whether they confirmed
    /// exactly now: a repeated click on the link changes nothing.
    pub fn confirm_subscriber(&self, token: &str) -> Result<Option<(Subscriber, bool)>> {
        self.with_conn(|conn| {
            let Some(known) = conn
                .query_row(
                    &format!("SELECT {SUBSCRIBER} FROM subscribers s WHERE s.token = ?1"),
                    params![token],
                    row_to_subscriber,
                )
                .optional()?
            else {
                return Ok(None);
            };
            if known.status != "pending" {
                return Ok(Some((known, false)));
            }

            let at = now();
            conn.execute(
                "UPDATE subscribers SET status = 'active', confirmed_at = ?2 WHERE id = ?1 AND status = 'pending'",
                params![known.id, at],
            )?;
            // They asked to be written to themselves: the earlier unsubscribe from cold
            // emails for this address is lifted. A whole domain and the owner's ban
            // stay.
            conn.execute(
                "DELETE FROM suppressions
                 WHERE target = ?2 AND reason IN ('unsubscribed', 'asked')
                   AND user_id = (SELECT user_id FROM lists WHERE id = ?1)",
                params![known.list_id, known.email.to_lowercase()],
            )?;
            Ok(Some((Subscriber { status: "active".into(), confirmed_at: Some(at), ..known }, true)))
        })
    }

    pub fn subscriber(&self, id: i64) -> Result<Option<Subscriber>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(&format!("SELECT {SUBSCRIBER} FROM subscribers s WHERE s.id = ?1"), params![id], row_to_subscriber)
                .optional()?)
        })
    }

    /// A subscriber, only for the owner of their list.
    pub fn subscriber_of(&self, user_id: i64, id: i64) -> Result<Option<Subscriber>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {SUBSCRIBER} FROM subscribers s JOIN lists l ON l.id = s.list_id
                         WHERE s.id = ?1 AND l.user_id = ?2"
                    ),
                    params![id, user_id],
                    row_to_subscriber,
                )
                .optional()?)
        })
    }

    pub fn subscriber_by_token(&self, token: &str) -> Result<Option<Subscriber>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {SUBSCRIBER} FROM subscribers s WHERE s.token = ?1"),
                    params![token],
                    row_to_subscriber,
                )
                .optional()?)
        })
    }

    /// A list's subscribers for the screen: by state, word and tag.
    pub fn list_subscribers(&self, list_id: i64, show: &str, query: &str, tag: &str, limit: i64, offset: i64) -> Result<Vec<Subscriber>> {
        let filter = subscriber_filter(show);
        let (word, tag) = (query.trim().to_lowercase(), tag_needle(tag));
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SUBSCRIBER} FROM subscribers s
                 WHERE s.list_id = ?1 {filter}
                   AND (?2 = '' OR instr(s.email, ?2) > 0 OR instr(lower_u(s.name), ?2) > 0)
                   AND (?3 = '' OR instr(s.tags, ?3) > 0)
                 ORDER BY s.created_at DESC, s.id DESC LIMIT ?4 OFFSET ?5"
            ))?;
            let rows = stmt.query_map(params![list_id, word, tag, limit, offset], row_to_subscriber)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn count_subscribers(&self, list_id: i64, show: &str, query: &str, tag: &str) -> Result<i64> {
        let filter = subscriber_filter(show);
        let (word, tag) = (query.trim().to_lowercase(), tag_needle(tag));
        self.with_conn(|conn| {
            Ok(conn.query_row(
                &format!(
                    "SELECT count(*) FROM subscribers s
                     WHERE s.list_id = ?1 {filter}
                       AND (?2 = '' OR instr(s.email, ?2) > 0 OR instr(lower_u(s.name), ?2) > 0)
                       AND (?3 = '' OR instr(s.tags, ?3) > 0)"
                ),
                params![list_id, word, tag],
                |row| row.get(0),
            )?)
        })
    }

    /// The whole list, for export.
    pub fn all_subscribers(&self, list_id: i64) -> Result<Vec<Subscriber>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {SUBSCRIBER} FROM subscribers s WHERE s.list_id = ?1 ORDER BY s.id"))?;
            let rows = stmt.query_map(params![list_id], row_to_subscriber)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The list's tags and how many subscribed people carry each, the most frequent
    /// first.
    pub fn list_tags(&self, list_id: i64, limit: usize) -> Result<Vec<(String, i64)>> {
        let stored: Vec<String> = self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT tags FROM subscribers WHERE list_id = ?1 AND status = 'active' AND tags != ' '")?;
            let rows = stmt.query_map(params![list_id], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut counts: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        for tags in stored {
            for tag in tags.split_whitespace() {
                *counts.entry(tag.to_string()).or_default() += 1;
            }
        }
        let mut out: Vec<(String, i64)> = counts.into_iter().collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.truncate(limit);
        Ok(out)
    }

    pub fn edit_subscriber(&self, id: i64, name: &str, fields: &serde_json::Map<String, serde_json::Value>, tags: &[String]) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE subscribers SET name = ?2, fields = ?3, tags = ?4 WHERE id = ?1",
                params![id, name.trim(), serde_json::Value::Object(fields.clone()).to_string(), crate::mailing::tags_stored(tags)],
            )?;
            Ok(())
        })
    }

    /// The owner unsubscribes a person themselves: at their request in an email, by
    /// phone. The owner cannot bring them back.
    pub fn retire_subscriber(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE subscribers SET status = 'unsubscribed', left_at = ?2
                 WHERE id = ?1 AND status IN ('active', 'pending')",
                params![id, now()],
            )?;
            Ok(())
        })
    }

    pub fn delete_subscriber(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM subscribers WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    /// A confirmation email left: the count is needed so that the subscribe form cannot
    /// be used to flood someone else's mailbox.
    pub fn note_confirm_sent(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE subscribers SET confirm_sent_at = ?2, confirm_count = confirm_count + 1 WHERE id = ?1",
                params![id, now()],
            )?;
            Ok(())
        })
    }

    /// How many addresses came from the list form in the last hour.
    pub fn joins_last_hour(&self, list_id: i64) -> Result<i64> {
        self.joins_last_hour_from(list_id, "form")
    }

    /// How many people came into the list in an hour by the named path.
    pub fn joins_last_hour_from(&self, list_id: i64, source: &str) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM subscribers WHERE list_id = ?1 AND source = ?3 AND created_at >= ?2",
                params![list_id, now() - 3600, source],
                |row| row.get(0),
            )?)
        })
    }

    /// A list subscriber by address: exactly this address, not similar ones.
    pub fn subscriber_in(&self, list_id: i64, email: &str) -> Result<Option<Subscriber>> {
        let Some(email) = clean_email(email) else {
            return Ok(None);
        };
        self.with_conn(|conn| Self::subscriber_by_email(conn, list_id, &email))
    }

    // ── Issues ──────────────────────────────────────────────────────────

    pub fn create_issue(&self, list_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            conn.execute("INSERT INTO issues (list_id, created_at) VALUES (?1, ?2)", params![list_id, now()])?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// A copy of an issue as a draft: the same email, a new sending.
    pub fn copy_issue(&self, id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO issues (list_id, subject, preheader, blocks, html, mode, segment, per_hour, track_opens, track_clicks, created_at)
                 SELECT list_id, subject, preheader, blocks, html, mode, segment, per_hour, track_opens, track_clicks, ?2
                 FROM issues WHERE id = ?1",
                params![id, now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn issue(&self, id: i64) -> Result<Option<Issue>> {
        self.with_conn(|conn| {
            Ok(conn.query_row(&format!("SELECT {ISSUE} FROM issues i WHERE i.id = ?1"), params![id], row_to_issue).optional()?)
        })
    }

    /// An issue, only for the owner of its list.
    pub fn issue_of(&self, user_id: i64, id: i64) -> Result<Option<Issue>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {ISSUE} FROM issues i JOIN lists l ON l.id = i.list_id WHERE i.id = ?1 AND l.user_id = ?2"),
                    params![id, user_id],
                    row_to_issue,
                )
                .optional()?)
        })
    }

    /// A list's issues with the count of each, newest on top.
    pub fn issues_of(&self, list_id: i64) -> Result<Vec<(Issue, IssueStats)>> {
        let issues: Vec<Issue> = self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {ISSUE} FROM issues i WHERE i.list_id = ?1 AND i.step = 0 ORDER BY i.created_at DESC, i.id DESC"
            ))?;
            let rows = stmt.query_map(params![list_id], row_to_issue)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        issues
            .into_iter()
            .map(|issue| {
                let stats = self.issue_stats(issue.id)?;
                Ok((issue, stats))
            })
            .collect()
    }

    /// Saves the email. A draft while it is a draft: an issue that
    /// is already leaving cannot be changed: half would get one email, half
    /// another. A chain email always: it goes to everyone at their own time.
    pub fn save_issue(&self, id: i64, edit: &IssueEdit) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE issues SET subject = ?2, preheader = ?3, blocks = ?4, html = ?5, segment = ?6, per_hour = ?7,
                        track_opens = ?8, track_clicks = ?9, mode = ?10, delay_hours = ?11
                 WHERE id = ?1 AND status IN ('draft', 'auto')",
                params![
                    id,
                    edit.subject.trim(),
                    edit.preheader.trim(),
                    edit.blocks,
                    edit.html,
                    edit.segment,
                    edit.per_hour.clamp(1, 20_000),
                    edit.track_opens,
                    edit.track_clicks,
                    if edit.mode == "html" { "html" } else { "blocks" },
                    edit.delay_hours.clamp(0, 24 * 365),
                ],
            )? > 0)
        })
    }

    /// Schedules an issue for sending: now (`None`) or at the set hour.
    pub fn schedule_issue(&self, id: i64, send_at: Option<i64>) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE issues SET status = 'scheduled', send_at = ?2, paused_why = '' WHERE id = ?1 AND status = 'draft'",
                params![id, send_at.unwrap_or_else(now)],
            )? > 0)
        })
    }

    /// Unschedules an issue that has not started leaving yet.
    pub fn unschedule_issue(&self, id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE issues SET status = 'draft', send_at = NULL WHERE id = ?1 AND status = 'scheduled'",
                params![id],
            )? > 0)
        })
    }

    /// Issues that are due to start.
    pub fn issues_due(&self, at: i64) -> Result<Vec<Issue>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {ISSUE} FROM issues i WHERE i.status = 'scheduled' AND i.send_at <= ?1 ORDER BY i.send_at, i.id"
            ))?;
            let rows = stmt.query_map(params![at], row_to_issue)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn issues_sending(&self) -> Result<Vec<Issue>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {ISSUE} FROM issues i WHERE i.status = 'sending' ORDER BY i.started_at, i.id"))?;
            let rows = stmt.query_map([], row_to_issue)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// An issue starts leaving: we remember the hour, the number of recipients and
    /// the email links: clicks are later counted by their ids.
    pub fn start_issue(&self, id: i64, at: i64, total: i64, links: &[String]) -> Result<bool> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let started = tx.execute(
                "UPDATE issues SET status = 'sending', started_at = ?2, total = ?3, paused_why = ''
                 WHERE id = ?1 AND status = 'scheduled'",
                params![id, at, total],
            )? > 0;
            if started {
                tx.execute("DELETE FROM issue_links WHERE issue_id = ?1", params![id])?;
                for (n, url) in links.iter().enumerate() {
                    tx.execute("INSERT INTO issue_links (issue_id, n, url) VALUES (?1, ?2, ?3)", params![id, n as i64, url])?;
                }
            }
            tx.commit()?;
            Ok(started)
        })
    }

    /// Stops an issue. `why` is empty if a person stopped it; otherwise
    /// the code of the reason the issue stopped by itself.
    pub fn pause_issue(&self, id: i64, why: &str) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE issues SET status = 'paused', paused_why = ?2 WHERE id = ?1 AND status = 'sending'",
                params![id, why],
            )? > 0)
        })
    }

    pub fn resume_issue(&self, id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE issues SET status = 'sending', paused_why = '' WHERE id = ?1 AND status = 'paused'",
                params![id],
            )? > 0)
        })
    }

    pub fn finish_issue(&self, id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE issues SET status = 'sent', finished_at = ?2 WHERE id = ?1 AND status = 'sending'",
                params![id, now()],
            )? > 0)
        })
    }

    /// Deletes an issue. One leaving right now is stopped first;
    /// a chain email is removed by its own door: `drop_series_step`.
    pub fn delete_issue(&self, id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute("DELETE FROM issues WHERE id = ?1 AND status != 'sending' AND step = 0", params![id])? > 0)
        })
    }

    // ── Email chain ─────────────────────────────────────────────────────

    /// Turns the list chain on and off. Turning on is a new starting
    /// point: the previous trouble (and its reason) stays in the past.
    pub fn set_series(&self, user_id: i64, list_id: i64, on: bool) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE lists SET series = ?3, series_why = '', series_at = CASE WHEN ?3 THEN ?4 ELSE series_at END
                 WHERE id = ?1 AND user_id = ?2",
                params![list_id, user_id, on, now()],
            )? > 0)
        })
    }

    /// The chain stops by itself, with a reason. `false` means it was already stopped.
    pub fn halt_series(&self, list_id: i64, why: &str) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute("UPDATE lists SET series = 0, series_why = ?2 WHERE id = ?1 AND series = 1", params![list_id, why])? > 0)
        })
    }

    /// What became of the list chain emails from the given minute: how many
    /// were attempted, how many bounced, how many left and how many complaints.
    pub fn series_window(&self, list_id: i64, since: i64) -> Result<(i64, i64, i64, i64)> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT coalesce(sum(d.sent_at IS NOT NULL OR d.bounced_at IS NOT NULL), 0),
                        coalesce(sum(d.bounced_at IS NOT NULL), 0),
                        coalesce(sum(d.sent_at IS NOT NULL), 0),
                        coalesce(sum(d.complained_at IS NOT NULL), 0)
                 FROM deliveries d JOIN issues i ON i.id = d.issue_id
                 WHERE i.list_id = ?1 AND i.step > 0 AND coalesce(d.sent_at, d.bounced_at, d.queued_at) >= ?2",
                params![list_id, since],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?)
        })
    }

    /// A list's chain emails, in order.
    pub fn series_steps(&self, list_id: i64) -> Result<Vec<Issue>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {ISSUE} FROM issues i WHERE i.list_id = ?1 AND i.step > 0 ORDER BY i.step"))?;
            let rows = stmt.query_map(params![list_id], row_to_issue)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Adds an email to the end of the chain. The first leaves right after
    /// subscribing, the next one a day after the previous; the delay is editable.
    pub fn add_series_step(&self, list_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            let last: i64 =
                conn.query_row("SELECT coalesce(max(step), 0) FROM issues WHERE list_id = ?1", params![list_id], |row| row.get(0))?;
            anyhow::ensure!(last < MAX_SERIES, crate::i18n::told("told_series_full"));
            conn.execute(
                "INSERT INTO issues (list_id, status, step, delay_hours, per_hour, created_at) VALUES (?1, 'auto', ?2, ?3, ?4, ?5)",
                params![list_id, last + 1, if last == 0 { 0 } else { 24 }, SERIES_PER_HOUR, now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Removes a chain email, only the last one: for those already on the way
    /// the count goes by position, and an email taken out of the middle would shift it.
    pub fn drop_series_step(&self, issue_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM issues WHERE id = ?1 AND step > 0
                   AND step = (SELECT max(step) FROM issues i WHERE i.list_id = issues.list_id)",
                params![issue_id],
            )? > 0)
        })
    }

    /// A subscriber starts the chain. `false` means they already started it: it does not go
    /// from the start a second time, even if the person left and came back.
    pub fn start_series_run(&self, subscriber_id: i64, next_at: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "INSERT INTO series_runs (subscriber_id, list_id, step_done, next_at, started_at)
                 SELECT s.id, s.list_id, 0, ?2, ?3 FROM subscribers s WHERE s.id = ?1
                 ON CONFLICT (subscriber_id) DO NOTHING",
                params![subscriber_id, next_at, now()],
            )? > 0)
        })
    }

    /// Lists where the chain runs.
    pub fn series_lists(&self) -> Result<Vec<i64>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id FROM lists WHERE series = 1 ORDER BY id")?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Who in the list is due for the next chain email: those who got
    /// the named number of emails; those waiting longer first. `beyond` also includes those
    /// who got more: that is how those waiting for an email that is no longer in the chain
    /// are found.
    ///
    /// The queue is split by email because each email has its own pace,
    /// and no list waits behind someone else's backlog. Those who left the list
    /// also stand in it: the processor ends their chain, and will not stumble on them
    /// a second time.
    pub fn series_due(&self, list_id: i64, step_done: i64, beyond: bool, at: i64, limit: i64) -> Result<Vec<Subscriber>> {
        let which = if beyond { ">=" } else { "=" };
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SUBSCRIBER}
                 FROM series_runs r
                 JOIN subscribers s ON s.id = r.subscriber_id
                 WHERE r.list_id = ?1 AND r.step_done {which} ?2 AND r.next_at IS NOT NULL AND r.next_at <= ?3
                 ORDER BY r.step_done, r.next_at LIMIT ?4"
            ))?;
            let rows = stmt.query_map(params![list_id, step_done, at, limit], row_to_subscriber)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Everyone waiting for this chain email: wait more: the email is not
    /// written or the list has nothing to send from.
    pub fn series_hold(&self, list_id: i64, step_done: i64, at: i64, until: i64) -> Result<usize> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE series_runs SET next_at = ?4
                 WHERE list_id = ?1 AND step_done = ?2 AND next_at IS NOT NULL AND next_at <= ?3",
                params![list_id, step_done, at, until],
            )?)
        })
    }

    /// The chain for a subscriber ended early: they left the list,
    /// the address does not exist or is on the stop list, there are no more emails.
    pub fn series_finish(&self, subscriber_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE series_runs SET next_at = NULL WHERE subscriber_id = ?1", params![subscriber_id])?;
            Ok(())
        })
    }

    /// A chain email left (or was skipped): the count and the next one's time. No
    /// time means the chain for the subscriber has ended.
    pub fn series_advance(&self, subscriber_id: i64, step_done: i64, next_at: Option<i64>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE series_runs SET step_done = ?2, next_at = ?3 WHERE subscriber_id = ?1",
                params![subscriber_id, step_done, next_at],
            )?;
            Ok(())
        })
    }

    /// The next email cannot be sent now: we will try later.
    pub fn series_postpone(&self, subscriber_id: i64, next_at: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE series_runs SET next_at = ?2 WHERE subscriber_id = ?1", params![subscriber_id, next_at])?;
            Ok(())
        })
    }

    /// How many of the list's subscribers are in the chain now and how many have completed it.
    /// Both are among the subscribed: someone who left the list did not complete the chain
    /// but abandoned it.
    pub fn series_counts(&self, list_id: i64) -> Result<(i64, i64)> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT coalesce(sum(r.next_at IS NOT NULL AND s.status = 'active'), 0),
                        coalesce(sum(r.next_at IS NULL AND s.status = 'active'), 0)
                 FROM series_runs r JOIN subscribers s ON s.id = r.subscriber_id
                 WHERE s.list_id = ?1",
                params![list_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
    }

    /// A chain email's links. New ones are appended at the end, the old ones stay
    /// on their ids: clicks from emails that already left go by these ids,
    /// and after the email is edited they must lead to the same place.
    pub fn add_issue_links(&self, issue_id: i64, links: &[String]) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut known: Vec<String> = {
                let mut stmt = conn.prepare("SELECT url FROM issue_links WHERE issue_id = ?1 ORDER BY n")?;
                let rows = stmt.query_map(params![issue_id], |row| row.get(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for url in links {
                if !known.contains(url) {
                    conn.execute(
                        "INSERT INTO issue_links (issue_id, n, url) VALUES (?1, ?2, ?3)",
                        params![issue_id, known.len() as i64, url],
                    )?;
                    known.push(url.clone());
                }
            }
            Ok(known)
        })
    }

    pub fn issue_links(&self, issue_id: i64) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT url FROM issue_links WHERE issue_id = ?1 ORDER BY n")?;
            let rows = stmt.query_map(params![issue_id], |row| row.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// How many subscribed people fit the filter: that many will get an issue
    /// sent now.
    pub fn audience(&self, list_id: i64, segment: &Segment) -> Result<i64> {
        let (clause, values) = segment_clause(segment, now());
        let mut all: Vec<Value> = vec![Value::Integer(list_id)];
        all.extend(values);
        self.with_conn(|conn| {
            Ok(conn.query_row(
                &format!("SELECT count(*) FROM subscribers s WHERE s.list_id = ? AND s.status = 'active'{clause}"),
                params_from_iter(all),
                |row| row.get(0),
            )?)
        })
    }

    /// Whom an issue email is due for: those subscribed before it started,
    /// fitting the filter, who have no email yet or whose email waits for a new
    /// attempt. Together with the subscriber, their previous delivery if there was one.
    pub fn next_recipients(&self, issue: &Issue, at: i64, limit: i64) -> Result<Vec<(Subscriber, Option<Delivery>)>> {
        let started = issue.started_at.unwrap_or(at);
        let (clause, values) = segment_clause(&issue.segment(), started);
        let mut all: Vec<Value> = vec![Value::Integer(issue.id), Value::Integer(issue.list_id), Value::Integer(started)];
        all.extend(values);
        all.push(Value::Integer(at));
        all.push(Value::Integer(limit));

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SUBSCRIBER}, {DELIVERY}
                 FROM subscribers s
                 LEFT JOIN deliveries d ON d.issue_id = ? AND d.subscriber_id = s.id
                 WHERE s.list_id = ? AND s.status = 'active'
                   AND coalesce(s.confirmed_at, s.created_at) <= ?{clause}
                   AND (d.id IS NULL OR (d.sent_at IS NULL AND d.failed IS NULL AND coalesce(d.retry_at, 0) <= ?))
                 ORDER BY s.id LIMIT ?"
            ))?;
            let rows = stmt.query_map(params_from_iter(all), |row| {
                let subscriber = row_to_subscriber(row)?;
                let delivery = match row.get::<_, Option<i64>>(16)? {
                    Some(_) => Some(Delivery {
                        id: row.get(16)?,
                        issue_id: row.get(17)?,
                        subscriber_id: row.get(18)?,
                        token: row.get(19)?,
                        message_id: row.get(20)?,
                        account_id: row.get(21)?,
                        to_addr: row.get(22)?,
                        sent_at: row.get(23)?,
                        failed: row.get(24)?,
                        attempts: row.get(25)?,
                        bounce: row.get(26)?,
                        left_at: row.get(27)?,
                    }),
                    None => None,
                };
                Ok((subscriber, delivery))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// To how many the issue email has not been sent yet, including those waiting for
    /// a new attempt. Zero means the issue has been sent out.
    pub fn remaining(&self, issue: &Issue) -> Result<i64> {
        let started = issue.started_at.unwrap_or_else(now);
        let (clause, values) = segment_clause(&issue.segment(), started);
        let mut all: Vec<Value> = vec![Value::Integer(issue.id), Value::Integer(issue.list_id), Value::Integer(started)];
        all.extend(values);
        self.with_conn(|conn| {
            Ok(conn.query_row(
                &format!(
                    "SELECT count(*)
                     FROM subscribers s
                     LEFT JOIN deliveries d ON d.issue_id = ? AND d.subscriber_id = s.id
                     WHERE s.list_id = ? AND s.status = 'active'
                       AND coalesce(s.confirmed_at, s.created_at) <= ?{clause}
                       AND (d.id IS NULL OR (d.sent_at IS NULL AND d.failed IS NULL))"
                ),
                params_from_iter(all),
                |row| row.get(0),
            )?)
        })
    }

    // ── Deliveries ──────────────────────────────────────────────────────

    /// Creates an email for a subscriber, or takes the previous one if this is a new
    /// attempt: the token stays the same, the links in the email do not change.
    pub fn open_delivery(&self, issue_id: i64, subscriber: &Subscriber, account_id: i64) -> Result<Delivery> {
        let token = super::outreach::new_token()?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO deliveries (issue_id, subscriber_id, token, account_id, to_addr, queued_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (issue_id, subscriber_id) DO UPDATE SET account_id = ?4, to_addr = ?5",
                params![issue_id, subscriber.id, token, account_id, subscriber.email, now()],
            )?;
            Ok(conn.query_row(
                &format!("SELECT {DELIVERY} FROM deliveries d WHERE d.issue_id = ?1 AND d.subscriber_id = ?2"),
                params![issue_id, subscriber.id],
                row_to_delivery,
            )?)
        })
    }

    /// The email id as it leaves in this attempt.
    pub fn set_delivery_message(&self, id: i64, message_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE deliveries SET message_id = ?2 WHERE id = ?1", params![id, message_id])?;
            Ok(())
        })
    }

    pub fn delivery_sent(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE deliveries SET sent_at = ?2, failed = NULL, retry_at = NULL, attempts = attempts + 1 WHERE id = ?1",
                params![id, now()],
            )?;
            Ok(())
        })
    }

    /// The server did not take the email and will not: the server's words stay with it.
    pub fn delivery_failed(&self, id: i64, error: &str) -> Result<()> {
        let error: String = error.chars().take(300).collect();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE deliveries SET failed = ?2, retry_at = NULL, attempts = attempts + 1 WHERE id = ?1",
                params![id, error],
            )?;
            Ok(())
        })
    }

    /// The server did not take the email but may take it later. Returns `true`
    /// when the attempts are over and the email is recorded as not sent.
    pub fn delivery_retry(&self, id: i64, error: &str, wait: i64) -> Result<bool> {
        let error: String = error.chars().take(300).collect();
        self.with_conn(|conn| {
            let attempts: i64 = conn.query_row("SELECT attempts FROM deliveries WHERE id = ?1", params![id], |row| row.get(0))?;
            if attempts + 1 >= MAX_ATTEMPTS {
                conn.execute(
                    "UPDATE deliveries SET failed = ?2, retry_at = NULL, attempts = attempts + 1 WHERE id = ?1",
                    params![id, error],
                )?;
                return Ok(true);
            }
            conn.execute(
                "UPDATE deliveries SET retry_at = ?2, attempts = attempts + 1 WHERE id = ?1",
                params![id, now() + wait],
            )?;
            Ok(false)
        })
    }

    pub fn delivery_by_token(&self, token: &str) -> Result<Option<Delivery>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(&format!("SELECT {DELIVERY} FROM deliveries d WHERE d.token = ?1"), params![token], row_to_delivery)
                .optional()?)
        })
    }

    /// A mailing email by its id: any of the named ones.
    pub fn delivery_by_message(&self, ids: &[String]) -> Result<Option<Delivery>> {
        self.with_conn(|conn| {
            for id in ids.iter().filter(|id| !id.is_empty()) {
                let found = conn
                    .query_row(
                        &format!("SELECT {DELIVERY} FROM deliveries d WHERE d.message_id = ?1 ORDER BY d.id DESC LIMIT 1"),
                        params![id],
                        row_to_delivery,
                    )
                    .optional()?;
                if found.is_some() {
                    return Ok(found);
                }
            }
            Ok(None)
        })
    }

    /// The last mailing email to this address from this mailbox, when
    /// the bounce did not name the email id.
    pub fn last_delivery_to(&self, account_id: i64, address: &str, since: i64) -> Result<Option<Delivery>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {DELIVERY} FROM deliveries d
                         WHERE d.to_addr = ?2 AND d.account_id = ?1 AND d.queued_at >= ?3 AND d.sent_at IS NOT NULL
                         ORDER BY d.queued_at DESC, d.id DESC LIMIT 1"
                    ),
                    params![account_id, address.trim(), since],
                    row_to_delivery,
                )
                .optional()?)
        })
    }

    /// The email bounced. `false` means the bounce for it is already recorded.
    pub fn delivery_bounced(&self, id: i64, fate: &str) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE deliveries SET bounced_at = ?2, bounce = ?3 WHERE id = ?1 AND bounced_at IS NULL",
                params![id, now(), fate],
            )? > 0)
        })
    }

    /// The subscriber's address does not exist: we no longer write to them.
    pub fn subscriber_bounced(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE subscribers SET status = 'bounced', left_at = ?2 WHERE id = ?1 AND status IN ('active', 'pending')",
                params![id, now()],
            )?;
            Ok(())
        })
    }

    /// The email did not arrive for a temporary reason. Returns how many such
    /// cases accumulated in a row.
    pub fn bump_soft_bounce(&self, id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            conn.execute("UPDATE subscribers SET soft_bounces = soft_bounces + 1 WHERE id = ?1", params![id])?;
            Ok(conn.query_row("SELECT soft_bounces FROM subscribers WHERE id = ?1", params![id], |row| row.get(0))?)
        })
    }

    /// The email was opened. `false` means there is no such email.
    pub fn note_open(&self, token: &str) -> Result<bool> {
        let at = now();
        self.with_conn(|conn| {
            let found = conn.execute(
                "UPDATE deliveries SET opens = opens + 1, opened_at = coalesce(opened_at, ?2) WHERE token = ?1",
                params![token, at],
            )? > 0;
            if found {
                conn.execute(
                    "UPDATE subscribers SET seen_at = ?2, soft_bounces = 0
                     WHERE id = (SELECT subscriber_id FROM deliveries WHERE token = ?1)",
                    params![token, at],
                )?;
            }
            Ok(found)
        })
    }

    /// An email link was clicked. Returns the address to lead to, and
    /// the subscriber: their data may stand in the link itself.
    pub fn note_click(&self, token: &str, n: i64) -> Result<Option<(String, Subscriber)>> {
        let at = now();
        self.with_conn(|conn| {
            let Some((delivery_id, issue_id, subscriber_id)) = conn
                .query_row("SELECT id, issue_id, subscriber_id FROM deliveries WHERE token = ?1", params![token], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
                })
                .optional()?
            else {
                return Ok(None);
            };
            let Some(url) = conn
                .query_row("SELECT url FROM issue_links WHERE issue_id = ?1 AND n = ?2", params![issue_id, n], |row| {
                    row.get::<_, String>(0)
                })
                .optional()?
            else {
                return Ok(None);
            };

            // Clicked means opened too: not all mail programs show
            // the counter image.
            conn.execute(
                "UPDATE deliveries SET clicks = clicks + 1, clicked_at = coalesce(clicked_at, ?2),
                        opened_at = coalesce(opened_at, ?2)
                 WHERE id = ?1",
                params![delivery_id, at],
            )?;
            conn.execute(
                "INSERT INTO delivery_clicks (delivery_id, n, clicks, first_at) VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT (delivery_id, n) DO UPDATE SET clicks = clicks + 1",
                params![delivery_id, n, at],
            )?;
            conn.execute("UPDATE subscribers SET seen_at = ?2, soft_bounces = 0 WHERE id = ?1", params![subscriber_id, at])?;

            let subscriber = conn.query_row(
                &format!("SELECT {SUBSCRIBER} FROM subscribers s WHERE s.id = ?1"),
                params![subscriber_id],
                row_to_subscriber,
            )?;
            Ok(Some((url, subscriber)))
        })
    }

    /// A subscriber leaves by a link from an email. Returns them, already left.
    pub fn leave_by_delivery(&self, token: &str) -> Result<Option<Subscriber>> {
        let at = now();
        self.with_conn(|conn| {
            let Some(subscriber_id) = conn
                .query_row("SELECT subscriber_id FROM deliveries WHERE token = ?1", params![token], |row| row.get::<_, i64>(0))
                .optional()?
            else {
                return Ok(None);
            };
            let left = conn.execute(
                "UPDATE subscribers SET status = 'unsubscribed', left_at = ?2 WHERE id = ?1 AND status IN ('active', 'pending')",
                params![subscriber_id, at],
            )? > 0;
            if left {
                conn.execute("UPDATE deliveries SET left_at = ?2 WHERE token = ?1", params![token, at])?;
            }
            Ok(Some(conn.query_row(
                &format!("SELECT {SUBSCRIBER} FROM subscribers s WHERE s.id = ?1"),
                params![subscriber_id],
                row_to_subscriber,
            )?))
        })
    }

    /// Someone who left changed their mind, with the same link, on the same page. Returns
    /// only someone who left on their own: a bounce and a complaint cannot be lifted this way.
    pub fn rejoin_by_delivery(&self, token: &str) -> Result<bool> {
        self.with_conn(|conn| {
            let back = conn.execute(
                "UPDATE subscribers SET status = 'active', left_at = NULL
                 WHERE status = 'unsubscribed' AND id = (SELECT subscriber_id FROM deliveries WHERE token = ?1)",
                params![token],
            )? > 0;
            if back {
                conn.execute("UPDATE deliveries SET left_at = NULL WHERE token = ?1", params![token])?;
            }
            Ok(back)
        })
    }

    /// A complaint about the email. `false` means a complaint about it is already recorded.
    pub fn delivery_complained(&self, id: i64) -> Result<bool> {
        let at = now();
        self.with_conn(|conn| {
            let fresh = conn.execute(
                "UPDATE deliveries SET complained_at = ?2 WHERE id = ?1 AND complained_at IS NULL",
                params![id, at],
            )? > 0;
            if fresh {
                conn.execute(
                    "UPDATE subscribers SET status = 'complained', left_at = ?2
                     WHERE id = (SELECT subscriber_id FROM deliveries WHERE id = ?1)",
                    params![id, at],
                )?;
            }
            Ok(fresh)
        })
    }

    pub fn issue_stats(&self, issue_id: i64) -> Result<IssueStats> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*),
                        coalesce(sum(sent_at IS NOT NULL), 0), coalesce(sum(failed IS NOT NULL), 0),
                        coalesce(sum(bounced_at IS NOT NULL), 0), coalesce(sum(opened_at IS NOT NULL), 0),
                        coalesce(sum(clicked_at IS NOT NULL), 0), coalesce(sum(left_at IS NOT NULL), 0),
                        coalesce(sum(complained_at IS NOT NULL), 0),
                        coalesce(sum(bounced_at IS NOT NULL AND sent_at IS NULL), 0)
                 FROM deliveries WHERE issue_id = ?1",
                params![issue_id],
                |row| {
                    Ok(IssueStats {
                        queued: row.get(0)?,
                        sent: row.get(1)?,
                        failed: row.get(2)?,
                        bounced: row.get(3)?,
                        opened: row.get(4)?,
                        clicked: row.get(5)?,
                        left: row.get(6)?,
                        complained: row.get(7)?,
                        refused: row.get(8)?,
                    })
                },
            )?)
        })
    }

    /// An issue's links and clicks on each.
    pub fn link_stats(&self, issue_id: i64) -> Result<Vec<LinkStat>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT l.n, l.url, count(c.delivery_id), coalesce(sum(c.clicks), 0)
                 FROM issue_links l
                 LEFT JOIN delivery_clicks c ON c.n = l.n
                      AND c.delivery_id IN (SELECT id FROM deliveries WHERE issue_id = ?1)
                 WHERE l.issue_id = ?1
                 GROUP BY l.n, l.url ORDER BY 3 DESC, l.n",
            )?;
            let rows = stmt.query_map(params![issue_id], |row| {
                Ok(LinkStat { n: row.get(0)?, url: row.get(1)?, people: row.get(2)?, clicks: row.get(3)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// An issue's latest emails with trouble: to whom it did not leave or bounced, and what
    /// the server said.
    pub fn issue_failures(&self, issue_id: i64, limit: i64) -> Result<Vec<(String, String)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT to_addr, coalesce(failed, bounce) FROM deliveries
                 WHERE issue_id = ?1 AND (failed IS NOT NULL OR bounced_at IS NOT NULL)
                 ORDER BY id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![issue_id, limit], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // ── Images ──────────────────────────────────────────────────────────

    pub fn add_media(&self, user_id: i64, token: &str, name: &str, mime: &str, size: i64, path: &str) -> Result<i64> {
        let name: String = name.chars().take(120).collect();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO media (user_id, token, name, mime, size, path, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![user_id, token, name, mime, size, path, now()],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn media_by_token(&self, token: &str) -> Result<Option<Media>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, user_id, token, name, mime, size, path, created_at FROM media WHERE token = ?1",
                    params![token],
                    row_to_media,
                )
                .optional()?)
        })
    }

    /// How many bytes of images the person has already put.
    pub fn media_weight(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row("SELECT coalesce(sum(size), 0) FROM media WHERE user_id = ?1", params![user_id], |row| row.get(0))?)
        })
    }
}

/// A tag in the form it is searched for in the tag string; empty means do not search.
fn tag_needle(tag: &str) -> String {
    let tag = tag.trim().trim_start_matches('#').to_lowercase();
    if tag.is_empty() { String::new() } else { format!(" {tag} ") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    /// A subscription from the form: that is what the subscribe page calls it.
    fn join_form(store: &Store, list: &List, new: &NewSubscriber) -> Result<Joined> {
        store.join(list, new, "form")
    }

    fn stand(confirm: bool) -> (Store, i64, List) {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let id = store.create_list(user, "News", None, "ru").unwrap();
        store
            .update_list(user, id, &ListEdit { name: "News".into(), confirm, lang: "ru".into(), open: true, ..Default::default() })
            .unwrap();
        let list = store.mailing_list(id).unwrap().unwrap();
        (store, user, list)
    }

    fn person(email: &str, name: &str, tags: &str) -> NewSubscriber {
        NewSubscriber { email: email.into(), name: name.into(), tags: crate::mailing::tags_of(tags), ..Default::default() }
    }

    fn imported(store: &Store, list: &List, email: &str, name: &str, tags: &str) -> i64 {
        match store.import_subscriber(list, &person(email, name, tags), "import").unwrap() {
            Imported::New(id) | Imported::Updated(id) | Imported::Same(id) => id,
            other => panic!("not imported: {other:?}"),
        }
    }

    fn status(store: &Store, id: i64) -> String {
        store.subscriber(id).unwrap().unwrap().status
    }

    /// An issue that is already leaving: everyone subscribed at this moment is its.
    fn sending(store: &Store, list: &List, segment: &str) -> Issue {
        let id = store.create_issue(list.id).unwrap();
        store
            .save_issue(id, &IssueEdit { subject: "Issue".into(), segment: segment.into(), per_hour: 600, ..Default::default() })
            .unwrap();
        store.schedule_issue(id, None).unwrap();
        let issue = store.issue(id).unwrap().unwrap();
        let total = store.audience(list.id, &issue.segment()).unwrap();
        assert!(store.start_issue(id, now() + 1, total, &["https://fornax.test/a".into(), "https://fornax.test/b".into()]).unwrap());
        store.issue(id).unwrap().unwrap()
    }

    #[test]
    fn a_list_is_created_with_a_token_and_seen_only_by_its_owner() {
        let (store, user, list) = stand(true);
        assert_eq!(list.key.len(), 20);
        assert!(list.confirm && list.open);
        assert_eq!(store.list_by_key(&list.key).unwrap().unwrap().id, list.id);
        assert!(store.list_by_key("no-such").unwrap().is_none());

        let other = store.create_user("other", "long-enough-pass", Role::User).unwrap();
        assert!(store.list_of(other, list.id).unwrap().is_none());
        assert!(store.list_of(user, list.id).unwrap().is_some());
        assert!(!store.delete_list(other, list.id).unwrap());
        assert!(store.create_list(user, "  ", None, "ru").is_err());
        // A language that does not exist is not given to the list.
        store.update_list(user, list.id, &ListEdit { name: "News".into(), lang: "xx".into(), ..Default::default() }).unwrap();
        assert_eq!(store.mailing_list(list.id).unwrap().unwrap().lang, "ru");
    }

    #[test]
    fn an_import_supplements_and_does_not_bring_back_those_who_left() {
        let (store, user, list) = stand(true);
        let olga = imported(&store, &list, " Olga@Partner.test ", "Olga", "client");
        assert_eq!(status(&store, olga), "active");
        assert_eq!(store.subscriber(olga).unwrap().unwrap().email, "olga@partner.test");

        // The same address again: without anything new it is "the same", with something new it is supplemented.
        assert_eq!(store.import_subscriber(&list, &person("olga@partner.test", "", ""), "import").unwrap(), Imported::Same(olga));
        let mut more = person("OLGA@partner.test", "", "sale");
        more.fields.insert("city".into(), "Austin".into());
        assert_eq!(store.import_subscriber(&list, &more, "import").unwrap(), Imported::Updated(olga));
        let now_olga = store.subscriber(olga).unwrap().unwrap();
        assert_eq!(now_olga.name, "Olga", "a name missing from the new file stays");
        assert_eq!(now_olga.tags, " client sale ");
        assert_eq!(now_olga.fields().get("city").and_then(|v| v.as_str()), Some("Austin"));

        // Not an address, and an address from the stop list, do not get into the list.
        assert_eq!(store.import_subscriber(&list, &person("not an address", "", ""), "import").unwrap(), Imported::Bad);
        store.suppress(user, "stop@partner.test", "manual", "").unwrap();
        assert_eq!(store.import_subscriber(&list, &person("stop@partner.test", "", ""), "import").unwrap(), Imported::Stopped);

        // A repeated import does not raise someone who unsubscribed.
        store.retire_subscriber(olga).unwrap();
        assert_eq!(store.import_subscriber(&list, &person("olga@partner.test", "Olya", ""), "import").unwrap(), Imported::Gone);
        assert_eq!(status(&store, olga), "unsubscribed");

        let stats = store.list_stats(list.id).unwrap();
        assert_eq!((stats.active, stats.unsubscribed, stats.total()), (0, 1, 1));
    }

    #[test]
    fn the_growth_line_counts_people_on_the_days_they_were_there() {
        let (store, _user, list) = stand(true);
        let day = 86400;
        let t = now();
        for (email, joined, left, status) in [
            ("old@a.test", t - 40 * day, None, "active"),
            ("new@a.test", t - 5 * day, None, "active"),
            ("gone@a.test", t - 20 * day, Some(t - 10 * day), "unsubscribed"),
            ("wait@a.test", t - 3 * day, None, "pending"),
        ] {
            store
                .with_conn(|conn| {
                    conn.execute(
                        "INSERT INTO subscribers (list_id, email, token, status, created_at, left_at) VALUES (?1, ?2, ?2, ?3, ?4, ?5)",
                        params![list.id, email, status, joined, left],
                    )?;
                    Ok(())
                })
                .unwrap();
        }
        let line = store.list_growth(list.id, 30).unwrap();
        assert_eq!(line.len(), 31, "a point a day and one for now");
        assert_eq!(line[0], 1, "thirty days ago only the oldest was there");
        assert_eq!(line[15], 2, "the one who left later still counts while there");
        assert_eq!(line[30], 2, "now: the oldest and the new one, not the pending");
        assert_eq!(*line.last().unwrap(), store.list_stats(list.id).unwrap().active);
    }

    #[test]
    fn a_person_subscribes_themselves_through_confirmation() {
        let (store, user, list) = stand(true);

        let Joined::New(pending) = join_form(&store, &list, &NewSubscriber { email: "ivan@site.test".into(), name: "Ivan".into(), ip: "203.0.113.9".into(), ..Default::default() }).unwrap() else {
            panic!("a new one was expected");
        };
        assert_eq!(pending.status, "pending");
        // An issue does not go to someone pending.
        assert_eq!(store.audience(list.id, &Segment::default()).unwrap(), 0);

        // The form a second time: they are still waiting.
        assert!(matches!(join_form(&store, &list, &person("IVAN@site.test", "", "")).unwrap(), Joined::Pending(_)));

        // A foreign token confirms nothing.
        assert!(store.confirm_subscriber("0".repeat(32).as_str()).unwrap().is_none());
        let (confirmed, fresh) = store.confirm_subscriber(&pending.token).unwrap().unwrap();
        assert!(fresh && confirmed.status == "active" && confirmed.confirmed_at.is_some());
        // A second click on the same link is no longer an event.
        assert!(!store.confirm_subscriber(&pending.token).unwrap().unwrap().1);
        assert_eq!(store.audience(list.id, &Segment::default()).unwrap(), 1);

        // The form does not touch a subscribed person, and the name is not changed by someone else's hand.
        assert_eq!(join_form(&store, &list, &person("ivan@site.test", "Not Ivan", "")).unwrap(), Joined::Active);
        assert_eq!(store.subscriber(pending.id).unwrap().unwrap().name, "Ivan");

        // Left and came back on their own: waiting for confirmation again.
        store.retire_subscriber(pending.id).unwrap();
        let Joined::Back(back) = join_form(&store, &list, &person("ivan@site.test", "", "")).unwrap() else { panic!("a return was expected") };
        assert_eq!((back.status.as_str(), back.left_at, back.confirmed_at), ("pending", None, None));

        // The owner's ban, a bounce and a complaint are not lifted by the form…
        store.suppress(user, "@blocked.test", "manual", "").unwrap();
        assert_eq!(join_form(&store, &list, &person("anna@blocked.test", "", "")).unwrap(), Joined::Stopped);
        // …but one's own subscription cancels an unsubscribe from cold emails, once confirmed.
        store.suppress(user, "petr@cold.test", "unsubscribed", "").unwrap();
        let Joined::New(petr) = join_form(&store, &list, &person("petr@cold.test", "", "")).unwrap() else { panic!("a new one was expected") };
        assert_eq!(store.suppressed(user, "petr@cold.test").unwrap().as_deref(), Some("unsubscribed"), "until confirmation the ban stands");
        store.confirm_subscriber(&petr.token).unwrap();
        assert_eq!(store.suppressed(user, "petr@cold.test").unwrap(), None);

        assert!(join_form(&store, &list, &person("not an address", "", "")).is_err());
    }

    #[test]
    fn without_confirmation_a_form_subscription_works_at_once() {
        let (store, _, list) = stand(false);
        let Joined::New(ivan) = join_form(&store, &list, &person("ivan@site.test", "", "")).unwrap() else { panic!("a new one was expected") };
        assert_eq!(ivan.status, "active");
        assert_eq!(store.joins_last_hour(list.id).unwrap(), 1);
    }

    #[test]
    fn filtering_by_tags_and_by_who_reads() {
        let (store, _, list) = stand(true);
        let olga = imported(&store, &list, "olga@partner.test", "Olga", "client sale");
        let ivan = imported(&store, &list, "ivan@site.test", "Ivan", "sales");
        let anna = imported(&store, &list, "anna@site.test", "Anna", "");
        // Ivan and Anna have been in the list for long, Olga read yesterday.
        store
            .with_conn(|conn| {
                conn.execute("UPDATE subscribers SET created_at = ?1 WHERE id IN (?2, ?3)", params![now() - 200 * 86400, ivan, anna])?;
                conn.execute("UPDATE subscribers SET seen_at = ?1 WHERE id = ?2", params![now() - 86400, olga])?;
                Ok(())
            })
            .unwrap();

        let segment = |json: &str| Segment::parse(json);
        assert_eq!(store.audience(list.id, &segment("{}")).unwrap(), 3);
        // The tag "sale" is not "sales".
        assert_eq!(store.audience(list.id, &segment(r#"{"tags":["sale"]}"#)).unwrap(), 1);
        assert_eq!(store.audience(list.id, &segment(r#"{"tags":["sale","sales"]}"#)).unwrap(), 2);
        // A percent sign in a tag is not an "any" pattern.
        assert_eq!(store.audience(list.id, &segment(r#"{"tags":["%"]}"#)).unwrap(), 0);
        assert_eq!(store.audience(list.id, &segment(r#"{"active_days":30}"#)).unwrap(), 1);
        // Silent for three months: those long in the list who have opened nothing;
        // someone who subscribed yesterday is not "silent".
        assert_eq!(store.audience(list.id, &segment(r#"{"quiet_days":90}"#)).unwrap(), 2);

        assert_eq!(store.list_tags(list.id, 10).unwrap(), vec![("client".to_string(), 1), ("sale".to_string(), 1), ("sales".to_string(), 1)]);
        assert_eq!(store.count_subscribers(list.id, "active", "ivan", "").unwrap(), 1);
        assert_eq!(store.count_subscribers(list.id, "", "", "#SALE").unwrap(), 1);
        assert_eq!(store.list_subscribers(list.id, "", "site.test", "", 10, 0).unwrap().len(), 2);
        assert_eq!(store.list_subscribers(list.id, "gone", "", "", 10, 0).unwrap().len(), 0);
    }

    #[test]
    fn an_issue_goes_to_everyone_once_and_remembers_failures() {
        let (store, _, list) = stand(true);
        let olga = imported(&store, &list, "olga@partner.test", "Olga", "");
        let ivan = imported(&store, &list, "ivan@site.test", "Ivan", "");
        let issue = sending(&store, &list, "{}");
        assert_eq!(issue.total, 2);
        // Someone who subscribed after the start does not get this issue.
        let late = imported(&store, &list, "late@site.test", "", "");
        store.with_conn(|conn| Ok(conn.execute("UPDATE subscribers SET created_at = ?1 WHERE id = ?2", params![now() + 60, late])?)).unwrap();

        let at = now() + 5;
        let batch = store.next_recipients(&issue, at, 10).unwrap();
        assert_eq!(batch.iter().map(|(s, d)| (s.id, d.is_some())).collect::<Vec<_>>(), vec![(olga, false), (ivan, false)]);
        assert_eq!(store.remaining(&issue).unwrap(), 2);

        let first = store.open_delivery(issue.id, &batch[0].0, 7).unwrap();
        store.set_delivery_message(first.id, "m1@fornax.test").unwrap();
        store.delivery_sent(first.id).unwrap();
        let second = store.open_delivery(issue.id, &batch[1].0, 7).unwrap();
        // The server is busy: the email waits, and it is not taken before its time.
        assert!(!store.delivery_retry(second.id, "451 later", 300).unwrap());
        assert!(store.next_recipients(&issue, at, 10).unwrap().is_empty());
        assert_eq!(store.remaining(&issue).unwrap(), 1, "one waiting for a new attempt is not sent out yet");

        // The time is up: the same email, with the same token.
        let again = store.next_recipients(&issue, at + 600, 10).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].1.as_ref().map(|d| d.token.clone()), Some(second.token.clone()));
        assert_eq!(store.open_delivery(issue.id, &again[0].0, 7).unwrap().token, second.token);

        // The attempts run out: on the fourth the email is recorded as not sent,
        // the issue is sent out.
        assert!(!store.delivery_retry(second.id, "451 later", 0).unwrap());
        assert!(!store.delivery_retry(second.id, "451 later", 0).unwrap());
        assert!(store.delivery_retry(second.id, "451 later", 0).unwrap());
        assert_eq!(store.remaining(&issue).unwrap(), 0);
        assert!(store.finish_issue(issue.id).unwrap());

        let stats = store.issue_stats(issue.id).unwrap();
        assert_eq!((stats.queued, stats.sent, stats.failed), (2, 1, 1));
        assert_eq!(store.issue_failures(issue.id, 5).unwrap(), vec![("ivan@site.test".to_string(), "451 later".to_string())]);
        assert_eq!(store.last_delivery_to(7, "OLGA@partner.test", 0).unwrap().map(|d| d.id), Some(first.id));
        assert_eq!(store.delivery_by_message(&["no".into(), "m1@fornax.test".into()]).unwrap().map(|d| d.id), Some(first.id));
    }

    #[test]
    fn a_draft_is_editable_and_a_leaving_issue_is_not() {
        let (store, user, list) = stand(true);
        imported(&store, &list, "olga@partner.test", "", "");
        let id = store.create_issue(list.id).unwrap();
        assert!(store.save_issue(id, &IssueEdit { subject: " Subject ".into(), per_hour: 0, ..Default::default() }).unwrap());
        let draft = store.issue(id).unwrap().unwrap();
        assert_eq!((draft.subject.as_str(), draft.per_hour, draft.editable()), ("Subject", 1, true));

        // In the queue it is no longer editable; taken off the queue, it is a draft again.
        assert!(store.schedule_issue(id, Some(now() + 3600)).unwrap());
        assert!(!store.save_issue(id, &IssueEdit { subject: "Another".into(), ..Default::default() }).unwrap());
        assert!(store.issues_due(now()).unwrap().is_empty(), "the hour has not come yet");
        assert_eq!(store.issues_due(now() + 7200).unwrap().len(), 1);
        assert!(store.unschedule_issue(id).unwrap());
        assert!(store.issue(id).unwrap().unwrap().editable());

        assert!(store.schedule_issue(id, None).unwrap());
        assert!(store.start_issue(id, now(), 1, &[]).unwrap());
        assert!(!store.start_issue(id, now(), 1, &[]).unwrap(), "an issue does not start a second time");
        assert!(!store.delete_issue(id).unwrap(), "a leaving issue is not deleted");
        assert!(store.pause_issue(id, "bounces:3:20").unwrap());
        assert_eq!(store.issue(id).unwrap().unwrap().paused_why, "bounces:3:20");
        assert!(store.issues_sending().unwrap().is_empty());
        assert!(store.resume_issue(id).unwrap());
        assert_eq!(store.issue(id).unwrap().unwrap().paused_why, "");

        // A copy is a draft of the same email; someone else does not see the issue.
        let copy = store.copy_issue(id).unwrap();
        let copied = store.issue(copy).unwrap().unwrap();
        assert_eq!((copied.status.as_str(), copied.subject.as_str(), copied.total), ("draft", "Subject", 0));
        let other = store.create_user("other", "long-enough-pass", Role::User).unwrap();
        assert!(store.issue_of(other, id).unwrap().is_none());
        assert!(store.issue_of(user, id).unwrap().is_some());
        assert_eq!(store.issues_of(list.id).unwrap().len(), 2);
    }

    #[test]
    fn opens_clicks_unsubscribes_and_complaints_land_on_the_email() {
        let (store, _, list) = stand(true);
        let olga = imported(&store, &list, "olga@partner.test", "Olga", "");
        let ivan = imported(&store, &list, "ivan@site.test", "Ivan", "");
        let issue = sending(&store, &list, "{}");
        let batch = store.next_recipients(&issue, now() + 5, 10).unwrap();
        let to_olga = store.open_delivery(issue.id, &batch[0].0, 7).unwrap();
        let to_ivan = store.open_delivery(issue.id, &batch[1].0, 7).unwrap();
        store.delivery_sent(to_olga.id).unwrap();
        store.delivery_sent(to_ivan.id).unwrap();

        // An open: the count goes on, "opened" is once; a foreign token misses.
        assert!(store.note_open(&to_olga.token).unwrap());
        assert!(store.note_open(&to_olga.token).unwrap());
        assert!(!store.note_open("0".repeat(32).as_str()).unwrap());
        assert!(store.subscriber(olga).unwrap().unwrap().seen_at.is_some());

        // A click by link id; an id the email does not have: nothing.
        let (url, who) = store.note_click(&to_ivan.token, 1).unwrap().unwrap();
        assert_eq!((url.as_str(), who.id), ("https://fornax.test/b", ivan));
        store.note_click(&to_ivan.token, 1).unwrap();
        assert!(store.note_click(&to_ivan.token, 9).unwrap().is_none());
        assert!(store.note_click("0".repeat(32).as_str(), 0).unwrap().is_none());

        let stats = store.issue_stats(issue.id).unwrap();
        // Someone who clicked also counts as having opened.
        assert_eq!((stats.sent, stats.opened, stats.clicked), (2, 2, 1));
        assert_eq!(
            store.link_stats(issue.id).unwrap(),
            vec![
                LinkStat { n: 1, url: "https://fornax.test/b".into(), people: 1, clicks: 2 },
                LinkStat { n: 0, url: "https://fornax.test/a".into(), people: 0, clicks: 0 },
            ]
        );

        // Unsubscribing by a link from the email, and coming back by the same link.
        assert_eq!(store.leave_by_delivery(&to_olga.token).unwrap().unwrap().status, "unsubscribed");
        assert_eq!(store.issue_stats(issue.id).unwrap().left, 1);
        assert!(store.leave_by_delivery("0".repeat(32).as_str()).unwrap().is_none());
        assert!(store.rejoin_by_delivery(&to_olga.token).unwrap());
        assert_eq!(status(&store, olga), "active");
        assert_eq!(store.issue_stats(issue.id).unwrap().left, 0);
        assert!(!store.rejoin_by_delivery(&to_olga.token).unwrap(), "there is nobody to bring back");

        // A bounce and a complaint, once each; someone who complained does not come back by a link.
        assert!(store.delivery_bounced(to_olga.id, "hard").unwrap());
        assert!(!store.delivery_bounced(to_olga.id, "hard").unwrap());
        store.subscriber_bounced(olga).unwrap();
        assert_eq!(status(&store, olga), "bounced");
        assert!(!store.rejoin_by_delivery(&to_olga.token).unwrap());

        assert!(store.delivery_complained(to_ivan.id).unwrap());
        assert!(!store.delivery_complained(to_ivan.id).unwrap());
        assert_eq!(status(&store, ivan), "complained");
        assert_eq!(join_form(&store, &list, &person("ivan@site.test", "", "")).unwrap(), Joined::Stopped);

        let stats = store.issue_stats(issue.id).unwrap();
        assert_eq!((stats.bounced, stats.complained), (1, 1));
        assert_eq!(store.bump_soft_bounce(olga).unwrap(), 1);
        assert_eq!(store.bump_soft_bounce(olga).unwrap(), 2);
    }

    #[test]
    fn deleting_a_list_takes_everything_of_its_own() {
        let (store, user, list) = stand(true);
        imported(&store, &list, "olga@partner.test", "", "");
        let issue = sending(&store, &list, "{}");
        let batch = store.next_recipients(&issue, now() + 5, 10).unwrap();
        let delivery = store.open_delivery(issue.id, &batch[0].0, 7).unwrap();
        store.delivery_sent(delivery.id).unwrap();
        store.note_click(&delivery.token, 0).unwrap();

        assert!(store.delete_list(user, list.id).unwrap());
        let left: i64 = store
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT (SELECT count(*) FROM subscribers) + (SELECT count(*) FROM issues) + (SELECT count(*) FROM deliveries)
                          + (SELECT count(*) FROM issue_links) + (SELECT count(*) FROM delivery_clicks)",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn an_image_is_found_by_token() {
        let (store, user, _) = stand(true);
        store.add_media(user, "abc123", "logo.png", "image/png", 2048, "/tmp/abc123.png").unwrap();
        let found = store.media_by_token("abc123").unwrap().unwrap();
        assert_eq!((found.mime.as_str(), found.size, found.user_id), ("image/png", 2048, user));
        assert!(store.media_by_token("no").unwrap().is_none());
        assert_eq!(store.media_weight(user).unwrap(), 2048);
    }

    #[test]
    fn a_chain_accumulates_emails_and_leads_a_subscriber_through_them() {
        let (store, user, list) = stand(true);
        let first = store.add_series_step(list.id).unwrap();
        let second = store.add_series_step(list.id).unwrap();
        let third = store.add_series_step(list.id).unwrap();
        let steps = store.series_steps(list.id).unwrap();
        assert_eq!(steps.iter().map(|i| (i.id, i.step, i.delay_hours, i.status.as_str())).collect::<Vec<_>>(),
                   vec![(first, 1, 0, "auto"), (second, 2, 24, "auto"), (third, 3, 24, "auto")]);
        assert!(steps.iter().all(|i| i.per_hour == SERIES_PER_HOUR), "a chain email has its own pace from the first day");
        // Chain emails are not issues: they are not in the issue list.
        assert!(store.issues_of(list.id).unwrap().is_empty());

        // Always editable; the delay within reasonable bounds.
        assert!(steps[0].editable() && steps[0].in_series());
        assert!(store.save_issue(second, &IssueEdit { subject: "In a week".into(), delay_hours: 168, ..Default::default() }).unwrap());
        assert!(store.save_issue(third, &IssueEdit { delay_hours: 1_000_000, ..Default::default() }).unwrap());
        let steps = store.series_steps(list.id).unwrap();
        assert_eq!((steps[1].subject.as_str(), steps[1].delay_hours, steps[2].delay_hours), ("In a week", 168, 24 * 365));
        // A chain email is not queued for sending.
        assert!(!store.schedule_issue(first, None).unwrap());

        // Only the last one is removed, and only by its own door.
        assert!(!store.drop_series_step(second).unwrap());
        assert!(!store.delete_issue(third).unwrap());
        assert!(store.drop_series_step(third).unwrap());
        assert_eq!(store.series_steps(list.id).unwrap().len(), 2);

        // A subscriber in the chain: starts once.
        let olga = imported(&store, &list, "olga@partner.test", "Olga", "");
        let at = now();
        assert!(store.start_series_run(olga, at - 10).unwrap());
        assert!(!store.start_series_run(olga, at + 999).unwrap(), "the chain does not go from the start a second time");
        // While the list chain is off, it is not among the running ones.
        assert!(store.series_lists().unwrap().is_empty());
        store.set_series(user, list.id, true).unwrap();
        assert!(store.mailing_list(list.id).unwrap().unwrap().series);
        assert_eq!(store.series_lists().unwrap(), vec![list.id]);
        let due = |step: i64, beyond: bool, at: i64| -> Vec<i64> {
            store.series_due(list.id, step, beyond, at, 10).unwrap().iter().map(|s| s.id).collect()
        };
        assert_eq!(due(0, false, at), vec![olga]);
        assert!(due(1, false, at).is_empty(), "those waiting for the first email are not waiting for the second");
        assert!(due(0, false, at - 60).is_empty(), "before the time, nobody");

        store.series_advance(olga, 1, Some(at + 3600)).unwrap();
        assert!(due(1, false, at).is_empty(), "it is not yet time for the next email");
        assert_eq!(due(1, false, at + 7200), vec![olga]);
        assert!(due(0, false, at + 7200).is_empty(), "and she no longer waits for the first email");
        assert_eq!(store.series_counts(list.id).unwrap(), (1, 0));
        store.series_postpone(olga, at + 99_999).unwrap();
        assert!(due(1, false, at + 7200).is_empty());
        // The email is not written: everyone waiting for it waits more.
        store.series_postpone(olga, at - 1).unwrap();
        assert_eq!(store.series_hold(list.id, 1, at, at + 3600).unwrap(), 1);
        assert!(due(1, false, at).is_empty());
        assert_eq!(store.series_hold(list.id, 1, at, at + 3600).unwrap(), 0, "there is nobody left to wait");
        // The email was removed from the chain: those waiting for it are found as "having received
        // no fewer", and for them the chain ends.
        store.series_postpone(olga, at - 1).unwrap();
        assert_eq!(due(1, true, at), vec![olga]);
        assert_eq!(due(0, true, at), vec![olga]);
        assert!(due(2, true, at).is_empty());
        // Someone who unsubscribed stands in the queue so that the processor ends
        // their chain; they are not among the "running" and "completed".
        store.retire_subscriber(olga).unwrap();
        assert_eq!(due(1, false, at), vec![olga]);
        assert_eq!(store.series_counts(list.id).unwrap(), (0, 0));
        store.series_finish(olga).unwrap();
        assert!(due(1, true, at).is_empty(), "for someone who ended the chain it no longer runs");
        assert_eq!(store.series_counts(list.id).unwrap(), (0, 0), "someone who abandoned it did not complete it");
        // Someone else's list does not get into this queue.
        let elsewhere = store.create_list(user, "Another", None, "ru").unwrap();
        let other_list = store.mailing_list(elsewhere).unwrap().unwrap();
        let ivan = imported(&store, &other_list, "ivan@site.test", "Ivan", "");
        store.start_series_run(ivan, at - 10).unwrap();
        assert!(due(0, true, at).is_empty());
        assert_eq!(store.series_due(elsewhere, 0, false, at, 10).unwrap().len(), 1);
        // Someone who went to the end and stayed in the list "completed".
        store.series_advance(ivan, 2, None).unwrap();
        assert_eq!(store.series_counts(elsewhere).unwrap(), (0, 1));

        // The chain stops by itself, with a reason; turning it on erases the reason and
        // sets a new starting point.
        assert!(store.halt_series(list.id, "bounces:6:50").unwrap());
        assert!(!store.halt_series(list.id, "bounces:7:51").unwrap(), "a stopped one cannot be stopped a second time");
        let halted = store.mailing_list(list.id).unwrap().unwrap();
        assert_eq!((halted.series, halted.series_why.as_str()), (false, "bounces:6:50"));
        store.with_conn(|conn| Ok(conn.execute("UPDATE lists SET series_at = 5 WHERE id = ?1", [list.id])?)).unwrap();
        store.set_series(user, list.id, true).unwrap();
        let again = store.mailing_list(list.id).unwrap().unwrap();
        assert!(again.series && again.series_why.is_empty() && again.series_at >= at);
        // Turning off by a person does not touch the starting point and writes no reason.
        store.set_series(user, list.id, false).unwrap();
        let off = store.mailing_list(list.id).unwrap().unwrap();
        assert!(!off.series && off.series_why.is_empty() && off.series_at == again.series_at);

        // Someone else cannot switch the chain; twelve emails is the limit.
        let other = store.create_user("other", "long-enough-pass", Role::User).unwrap();
        assert!(!store.set_series(other, list.id, false).unwrap());
        for _ in 2..MAX_SERIES {
            store.add_series_step(list.id).unwrap();
        }
        assert!(store.add_series_step(list.id).is_err());
    }

    #[test]
    fn chain_email_links_are_only_appended() {
        let (store, _, list) = stand(true);
        let step = store.add_series_step(list.id).unwrap();
        let (a, b, c) = ("https://fornax.test/a".to_string(), "https://fornax.test/b".to_string(), "https://fornax.test/c".to_string());
        assert_eq!(store.add_issue_links(step, &[a.clone(), b.clone()]).unwrap(), vec![a.clone(), b.clone()]);
        // The email was edited: the first link is gone, a third appeared.
        // The ids of the old ones did not shift: clicks from sent emails go by them.
        assert_eq!(store.add_issue_links(step, &[b.clone(), c.clone()]).unwrap(), vec![a.clone(), b.clone(), c.clone()]);
        assert_eq!(store.issue_links(step).unwrap(), vec![a, b, c]);
    }
}
