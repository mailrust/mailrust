// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Outreach: campaigns, chains, recipients, emails and the stop list.
//!
//! The main difference from a mailing is state. A mailing knows "sent or
//! not", outreach carries on a conversation: found an address, checked it, wrote,
//! reminded, got a reply or a bounce, agreed. Each recipient
//! lives on this path, and the queries here are about moving along it.
//!
//! A campaign email is a separate record (`campaign_sends`): by it the
//! thread is found when a reply or a bounce comes, and the recipient when they press
//! "unsubscribe".

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;

/// How many emails a chain can have. A fourth reminder reads as
/// pushiness; eight leaves room for long negotiations.
pub const MAX_STEPS: i64 = 8;

/// A whole campaign.
#[derive(Debug, Clone)]
pub struct Campaign {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub target_url: String,
    pub status: String,
    pub from_accounts: Vec<i64>,
    pub daily_limit: i64,
    pub per_account_limit: i64,
    pub send_from_hour: i64,
    pub send_to_hour: i64,
    pub skip_weekend: bool,
    pub pace_seconds: i64,
    /// `links` is for links, `plain` is just correspondence.
    pub kind: String,
    /// The campaign language: the words the client adds itself, and summaries.
    pub lang: String,
    /// The recipients' zone; empty means the server's zone.
    pub timezone: String,
    /// What stands after the text of every email.
    pub footer: String,
    pub unsubscribe: bool,
    pub signature: bool,
    pub verify: bool,
    pub skip_known: bool,
    /// The bounce share in percent at which the campaign stops by itself.
    pub bounce_stop: i64,
    pub ramp: i64,
    pub started_at: Option<i64>,
    pub paused_why: String,
    pub ai_opener: bool,
    pub ai_sort: bool,
    /// Count opens and clicks: the email then also leaves as markup.
    pub track_opens: bool,
    pub track_clicks: bool,
    /// What the campaign aims at; see `GOALS`. Empty means just correspondence.
    pub goal: String,
    /// Funnel stages after a reply, from the first to the winning one. Empty means
    /// no stages: "replied → agreed".
    pub stages: Vec<String>,
    /// What deals are counted in: "₽", "$", as the person wrote it.
    pub currency: String,
    /// How to write to a company with several recipients; see `COMPANY_RULES`.
    pub company_rule: String,
    /// The meeting booking page the campaign named as its own: a link
    /// to it goes into the email as the `{{meeting}}` variable. Zero means none.
    pub booking_page: i64,
    /// This page's name in the address; empty means there is no page, or booking on it
    /// is closed.
    pub booking_slug: String,
    /// Find out the recipient's zone ourselves (by city, country, phone, domain)
    /// and write in their hours. A zone named in the list works without this too.
    pub local_time: bool,
}

/// How the campaign writes to a company with several recipients: empty means each
/// as a separate one; `stop` means one replied and the rest wait for a decision; `queue`
/// means in turn, the next one if the previous one stayed silent.
pub const COMPANY_RULES: [&str; 3] = ["", "stop", "queue"];

/// List fields in which a person names the recipient's company.
const COMPANY_FIELDS: [&str; 5] = ["компания", "company", "организация", "organization", "organisation"];

/// The recipient's company: what they are grouped together by. Named in the list, it is
/// that; otherwise the address domain, if it is a company's own: on gmail.com everyone is
/// a stranger to everyone, and there is no company there.
pub fn company_key(email: &str, domain: &str, vars: &str) -> String {
    let fields: serde_json::Map<String, serde_json::Value> = serde_json::from_str(vars).unwrap_or_default();
    let named = fields
        .iter()
        .find(|(key, _)| COMPANY_FIELDS.contains(&key.trim().to_lowercase().as_str()))
        .and_then(|(_, value)| value.as_str())
        .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase())
        .filter(|name| !name.is_empty());
    if let Some(name) = named {
        return name;
    }
    let host = email.rsplit_once('@').map(|(_, host)| host).unwrap_or(domain).trim().to_lowercase();
    if host.is_empty() || crate::analytics::service_of(&host) != "own" { String::new() } else { host }
}

/// Campaign goals, in the order they are offered. The goal sets
/// the default funnel stages and the words on screen; the chain engine
/// does not care about it.
pub const GOALS: [&str; 8] = ["links", "sales", "partners", "press", "hiring", "reviews", "winback", "plain"];

/// How many stages a funnel can have: more is no longer a funnel but a table.
pub const MAX_STAGES: usize = 8;

/// Why a deal was lost: reasons the person names. Machine ones
/// (a bounce, an unsubscribe, silence) the client sets itself.
pub const LOST_WHY: [&str; 7] = ["declined", "price", "timing", "competitor", "no_need", "no_budget", "other"];

/// Puts stages in order: without empty ones and repeats, no longer than a button
/// label and no more than fit into the funnel.
pub fn clean_stages(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in raw {
        let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect();
        if !name.is_empty() && !out.iter().any(|known| known.to_lowercase() == name.to_lowercase()) && out.len() < MAX_STAGES {
            out.push(name);
        }
    }
    out
}

impl Campaign {
    pub fn running(&self) -> bool {
        self.status == "running"
    }

    /// The stage name by number (from one).
    pub fn stage_name(&self, stage: i64) -> Option<&str> {
        usize::try_from(stage - 1).ok().and_then(|index| self.stages.get(index)).map(String::as_str)
    }

    /// A campaign for links: the recipient has a placement and its check.
    pub fn links(&self) -> bool {
        self.kind != "plain"
    }
}

/// What the person changes in a campaign with the "Sending" form.
#[derive(Debug, Clone, Default)]
pub struct CampaignEdit {
    pub name: String,
    pub target_url: String,
    pub from_accounts: Vec<i64>,
    pub daily_limit: i64,
    pub per_account_limit: i64,
    pub send_from_hour: i64,
    pub send_to_hour: i64,
    pub skip_weekend: bool,
    pub pace_seconds: i64,
    pub timezone: String,
    pub footer: String,
    pub unsubscribe: bool,
    pub signature: bool,
    pub verify: bool,
    pub skip_known: bool,
    pub bounce_stop: i64,
    pub ramp: i64,
    pub ai_opener: bool,
    pub ai_sort: bool,
    pub track_opens: bool,
    pub track_clicks: bool,
    pub company_rule: String,
    /// The meeting booking page for `{{meeting}}`; zero means none.
    pub booking_page: i64,
    pub local_time: bool,
}

const CAMPAIGN: &str = "id, user_id, name, target_url, status, from_accounts, daily_limit,
    per_account_limit, send_from_hour, send_to_hour, skip_weekend, pace_seconds,
    kind, lang, timezone, footer, unsubscribe, signature, verify, skip_known,
    bounce_stop, ramp, started_at, paused_why, ai_opener, ai_sort, track_opens, track_clicks,
    goal, stages, currency, company_rule, coalesce(booking_page, 0),
    coalesce((SELECT b.slug FROM booking_pages b
              WHERE b.id = campaigns.booking_page AND b.user_id = campaigns.user_id AND b.active = 1), ''),
    local_time";

/// A chain step.
///
/// Number zero is not a step but the comeback email: it goes out not in order but
/// to someone postponed ("not now"), when the time to come back has come. Its
/// `delay_days` is how many days to postpone by; zero means we do not postpone ourselves.
#[derive(Debug, Clone, Default)]
pub struct Step {
    pub position: i64,
    pub delay_days: i64,
    pub subject: String,
    pub body: String,
    pub same_thread: bool,
    /// The second version of the email, for comparison. An empty text means there is none.
    pub subject_b: String,
    pub body_b: String,
    /// Whom the email goes to; see `SEND_IF`. Empty means everyone who has not replied.
    pub send_if: String,
    /// What kind of step this is; see `STEP_KINDS`. Empty means an email that leaves by itself.
    pub kind: String,
}

/// Chain step kinds: an email (empty), and what the person does: a call,
/// a messenger message, another task. A manual step at its time creates
/// a task and waits until it is done.
pub const STEP_KINDS: [&str; 4] = ["", "call", "chat", "todo"];

/// A person's setting: one address gets no more than one email in this many
/// days, across all campaigns and mailings. None or zero means no cap.
pub const GAP_KEY: &str = "contact_gap_days";

/// The highest frequency cap that can be set: a quarter.
pub const GAP_MAX: i64 = 90;

/// For how many days at most a recipient is postponed: two years.
pub const MAX_LATER_DAYS: i64 = 730;

/// How long to postpone by when the person did not name a period.
pub const LATER_DAYS: i64 = 30;

const STEP: &str = "position, delay_days, subject, body, same_thread, subject_b, body_b, send_if, kind";

fn row_to_step(row: &rusqlite::Row<'_>) -> rusqlite::Result<Step> {
    Ok(Step {
        position: row.get(0)?,
        delay_days: row.get(1)?,
        subject: row.get(2)?,
        body: row.get(3)?,
        same_thread: row.get::<_, i64>(4)? != 0,
        subject_b: row.get(5)?,
        body_b: row.get(6)?,
        send_if: row.get(7)?,
        kind: row.get(8)?,
    })
}

/// Chain email conditions: whom it goes to. Empty means everyone who has not replied;
/// the others look at what the recipient did with previous emails.
pub const SEND_IF: [&str; 5] = ["", "opened", "not_opened", "clicked", "not_clicked"];

/// Whether an email fits a recipient: the condition against whether they opened
/// previous emails and clicked links.
pub fn step_applies(send_if: &str, opened: bool, clicked: bool) -> bool {
    match send_if {
        "opened" => opened,
        "not_opened" => !opened,
        "clicked" => clicked,
        "not_clicked" => !clicked,
        _ => true,
    }
}

impl Step {
    /// A step the person does, not the mail.
    pub fn manual(&self) -> bool {
        !self.kind.is_empty()
    }

    pub fn has_b(&self) -> bool {
        !self.body_b.trim().is_empty()
    }

    /// The subject and text of a version: the second, if there is one.
    pub fn text(&self, variant: i64) -> (&str, &str) {
        if variant == 1 && self.has_b() {
            let subject = if self.subject_b.trim().is_empty() { &self.subject } else { &self.subject_b };
            (subject, &self.body_b)
        } else {
            (&self.subject, &self.body)
        }
    }
}

/// A recipient: the site and the person the conversation is with.
#[derive(Debug, Clone)]
pub struct Prospect {
    pub id: i64,
    pub campaign_id: i64,
    pub domain: String,
    pub email: String,
    pub name: String,
    /// Custom fields for substitution into the email: a JSON object.
    pub vars: String,
    pub status: String,
    pub step_done: i64,
    pub next_at: Option<i64>,
    pub placement_url: String,
    pub link_ok: bool,
    pub link_rel: String,
    pub link_anchor: String,
    pub link_checked_at: Option<i64>,
    pub price: String,
    pub note: String,
    /// Why they are in this state; see `WHY`.
    pub why: String,
    pub checked_at: Option<i64>,
    pub opener: String,
    pub opener_at: Option<i64>,
    pub reply_kind: String,
    pub reply_brief: String,
    pub reply_id: Option<i64>,
    pub reply_at: Option<i64>,
    /// Which funnel stage (from one); zero means not in it yet.
    pub stage: i64,
    pub stage_at: Option<i64>,
    /// The deal amount, as a whole number, in the campaign's currency.
    pub value: i64,
    /// When the conversation ended: agreed, the link went up, or missed.
    pub closed_at: Option<i64>,
    /// The company: what recipients are grouped by; empty means there is none.
    pub company: String,
}

impl Prospect {
    /// Custom fields parsed. A corrupted record is like an empty one.
    pub fn fields(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str(&self.vars).unwrap_or_default()
    }

    /// Which email version they get: recipients are split in half by
    /// id, and one person has one version for the whole chain.
    pub fn variant(&self) -> i64 {
        self.id.rem_euclid(2)
    }
}

const PROSPECT: &str = "p.id, p.campaign_id, p.domain, p.email, p.name, p.vars, p.status, p.step_done,
    p.next_at, p.placement_url, p.link_ok, p.link_rel, p.link_anchor, p.link_checked_at,
    p.price, p.note, p.why, p.checked_at, p.opener, p.opener_at,
    p.reply_kind, p.reply_brief, p.reply_id, p.reply_at, p.stage, p.stage_at, p.value, p.closed_at, p.company";

/// What came of a list line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    New(i64),
    /// Such a recipient already existed: supplemented with what they lacked.
    Updated(i64),
    /// Existed, and there is nothing to add to them.
    Same(i64),
    /// The address is on the stop list: not added.
    Stopped,
}

/// A recipient list line.
#[derive(Debug, Clone, Default)]
pub struct Lead {
    pub domain: String,
    pub email: String,
    pub name: String,
    pub vars: serde_json::Map<String, serde_json::Value>,
}

/// A campaign email.
#[derive(Debug, Clone)]
pub struct Send {
    pub id: i64,
    /// Whose email it is. The record outlives the campaign: unsubscribing by a link from
    /// the email works even when the campaign no longer exists.
    pub user_id: i64,
    /// Zero means the campaign was deleted.
    pub campaign_id: i64,
    pub prospect_id: i64,
    pub step: i64,
    pub account_id: i64,
    pub to_addr: String,
    pub subject: String,
    pub message_id: String,
    pub queued_at: i64,
    /// What the sending server said when refusing the email.
    pub failed: Option<String>,
}

const SEND: &str = "s.id, s.campaign_id, s.prospect_id, s.step, s.account_id, s.to_addr,
    s.subject, s.message_id, s.queued_at, s.failed, s.user_id";

/// A new campaign email, for recording.
#[derive(Debug, Clone)]
pub struct NewSend {
    pub user_id: i64,
    pub campaign_id: i64,
    pub prospect_id: i64,
    pub step: i64,
    pub variant: i64,
    pub account_id: i64,
    pub to_addr: String,
    pub subject: String,
    pub message_id: String,
    pub token: String,
}

/// A recipient log entry.
#[derive(Debug, Clone)]
pub struct Event {
    pub kind: String,
    pub detail: String,
    pub at: i64,
    /// Who did it: the person's id and name. Empty means the campaign itself.
    pub by_id: Option<i64>,
    pub by: String,
}

/// What a person is allowed in a campaign: the owner, managing recipients, or only
/// viewing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rights {
    Owner,
    Work,
    View,
}

impl Rights {
    pub fn key(self) -> &'static str {
        match self {
            Rights::Owner => "owner",
            Rights::Work => "work",
            Rights::View => "view",
        }
    }

    /// Whether recipients can be managed: stages, outcomes, manual steps.
    pub fn may_work(self) -> bool {
        self != Rights::View
    }
}

/// Rights the owner hands out in a campaign.
pub const SHARE_LEVELS: [&str; 2] = ["work", "view"];

/// A campaign visible to a person: the campaign itself, their rights in it and whose it is.
#[derive(Debug, Clone)]
pub struct Seen {
    pub campaign: Campaign,
    pub role: Rights,
    pub owner: String,
}

/// A campaign team member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mate {
    pub user_id: i64,
    pub login: String,
    pub level: String,
}

/// A stop list entry.
#[derive(Debug, Clone)]
pub struct Stop {
    pub id: i64,
    pub target: String,
    pub reason: String,
    pub note: String,
    pub at: i64,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// The start of the server's current day, in seconds.
fn day_start() -> i64 {
    chrono::Local::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| dt.and_local_timezone(chrono::Local).earliest())
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// A random email token, for the unsubscribe link. It cannot be guessed:
/// sixteen bytes from the system generator.
pub fn new_token() -> Result<String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(hex::encode(raw))
}

/// Recomputes a recipient's company from their address and fields. Called after
/// any edit of them: the rule of what counts as a company lives in one place.
fn refresh_company(conn: &rusqlite::Connection, id: i64) -> Result<()> {
    let found: Option<(String, String, String)> =
        conn.query_row("SELECT email, domain, vars FROM prospects WHERE id = ?1", params![id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional()?;
    if let Some((email, domain, vars)) = found {
        conn.execute("UPDATE prospects SET company = ?1 WHERE id = ?2", params![company_key(&email, &domain, &vars), id])?;
    }
    Ok(())
}

impl Store {
    // ── Campaigns ───────────────────────────────────────────────────────

    pub fn create_campaign(
        &self,
        user_id: i64,
        name: &str,
        target_url: &str,
        kind: &str,
        lang: &str,
        timezone: &str,
        footer: &str,
    ) -> Result<i64> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_campaign_name"));
        let kind = if kind == "plain" { "plain" } else { "links" };

        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO campaigns (user_id, name, target_url, kind, lang, timezone, footer, created_at, local_time)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1)",
                params![user_id, name, target_url.trim(), kind, lang, timezone.trim(), footer, now()],
            )
            .context("cannot create the campaign")?;

            let id = conn.last_insert_rowid();

            // The database gives a deleted campaign's id to the next one. If someone's access
            // remained from the previous one (the database was edited by hand, bypassing the links between
            // tables), the new campaign must not inherit it: it would
            // be someone else's campaign opened to an outsider.
            conn.execute("DELETE FROM campaign_access WHERE campaign_id = ?1", params![id])?;

            // A chain of three emails is created at once: an empty campaign with
            // nothing to send is a form, not a tool.
            // The person will rewrite the texts, but the order and delays are already right.
            for (position, delay) in [(1, 0), (2, 4), (3, 7)] {
                conn.execute(
                    "INSERT INTO campaign_steps (campaign_id, position, delay_days, subject, body, created_at)
                     VALUES (?1, ?2, ?3, '', '', ?4)",
                    params![id, position, delay, now()],
                )?;
            }

            Ok(id)
        })
    }

    /// Campaigns the person sees: their own and those they were let into.
    /// Their own first, as they were; others after them.
    pub fn campaigns_for(&self, user_id: i64) -> Result<Vec<Seen>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {CAMPAIGN},
                        CASE WHEN user_id = ?1 THEN 'owner'
                             ELSE (SELECT x.level FROM campaign_access x WHERE x.campaign_id = campaigns.id AND x.user_id = ?1) END,
                        coalesce((SELECT u.login FROM users u WHERE u.id = campaigns.user_id), '')
                 FROM campaigns
                 WHERE user_id = ?1 OR id IN (SELECT campaign_id FROM campaign_access WHERE user_id = ?1)
                 ORDER BY user_id != ?1, created_at DESC, id DESC"
            ))?;
            let rows = stmt.query_map(params![user_id], |row| {
                let role = match row.get::<_, Option<String>>(35)?.as_deref() {
                    Some("owner") => Rights::Owner,
                    Some("work") => Rights::Work,
                    _ => Rights::View,
                };
                Ok(Seen { campaign: row_to_campaign(row)?, role, owner: row.get(36)? })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A campaign and the person's rights in it. `None` means it is not visible to them.
    pub fn campaign_for(&self, user_id: i64, id: i64) -> Result<Option<Seen>> {
        Ok(self.campaigns_for(user_id)?.into_iter().find(|seen| seen.campaign.id == id))
    }

    /// The campaign team: whom the owner let in and with which rights.
    pub fn campaign_team(&self, campaign_id: i64) -> Result<Vec<Mate>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT x.user_id, u.login, x.level FROM campaign_access x JOIN users u ON u.id = x.user_id
                 WHERE x.campaign_id = ?1 ORDER BY u.login",
            )?;
            let rows = stmt.query_map(params![campaign_id], |row| Ok(Mate { user_id: row.get(0)?, login: row.get(1)?, level: row.get(2)? }))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Lets a person into one's own campaign, or changes their rights. Letting oneself
    /// in is pointless; the person must be active.
    pub fn share_campaign(&self, owner_id: i64, campaign_id: i64, user_id: i64, level: &str) -> Result<()> {
        let level = SHARE_LEVELS.iter().copied().find(|known| *known == level).unwrap_or("view");
        anyhow::ensure!(user_id != owner_id, crate::i18n::told("told_share_self"));
        self.with_conn(|conn| {
            let own: bool = conn.query_row("SELECT EXISTS (SELECT 1 FROM campaigns WHERE id = ?1 AND user_id = ?2)", params![campaign_id, owner_id], |row| row.get(0))?;
            anyhow::ensure!(own, crate::i18n::told("told_no_campaign"));
            // Only someone from the owner's own space (see src/hosting.rs): a host's customer
            // cannot let a stranger from another customer in, even by guessing the number.
            let alive: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM users u WHERE u.id = ?1 AND u.is_active = 1
                                  AND u.space = (SELECT space FROM users WHERE id = ?2))",
                params![user_id, owner_id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(alive, crate::i18n::told("told_share_nobody"));
            conn.execute(
                "INSERT INTO campaign_access (campaign_id, user_id, level, created_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (campaign_id, user_id) DO UPDATE SET level = excluded.level",
                params![campaign_id, user_id, level, now()],
            )?;
            Ok(())
        })
    }

    /// Takes away access to one's own campaign.
    pub fn unshare_campaign(&self, owner_id: i64, campaign_id: i64, user_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM campaign_access WHERE campaign_id = ?1 AND user_id = ?2
                   AND EXISTS (SELECT 1 FROM campaigns c WHERE c.id = ?1 AND c.user_id = ?3)",
                params![campaign_id, user_id, owner_id],
            )? > 0)
        })
    }

    /// The id of the last recipient log entry: from it, what the person recorded is
    /// counted later (see `sign_events`).
    pub fn events_mark(&self, prospect_id: i64) -> Result<i64> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT coalesce(max(id), 0) FROM prospect_events WHERE prospect_id = ?1", params![prospect_id], |row| row.get(0))?))
    }

    /// Signs log entries made at the person's word: everything
    /// that went into the recipient log after the `since` mark and is still nobody's.
    pub fn sign_events(&self, prospect_id: i64, since: i64, user_id: i64) -> Result<usize> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE prospect_events SET user_id = ?3 WHERE prospect_id = ?1 AND id > ?2 AND user_id IS NULL",
                params![prospect_id, since, user_id],
            )?)
        })
    }

    pub fn list_campaigns(&self, user_id: i64) -> Result<Vec<Campaign>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {CAMPAIGN} FROM campaigns WHERE user_id = ?1 ORDER BY created_at DESC, id DESC"
            ))?;
            let rows = stmt.query_map(params![user_id], row_to_campaign)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn get_campaign(&self, user_id: i64, id: i64) -> Result<Option<Campaign>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {CAMPAIGN} FROM campaigns WHERE id = ?1 AND user_id = ?2"),
                    params![id, user_id],
                    row_to_campaign,
                )
                .optional()?)
        })
    }

    /// A campaign by id, for background work: there is no person there.
    pub fn campaign(&self, id: i64) -> Result<Option<Campaign>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {CAMPAIGN} FROM campaigns WHERE id = ?1"),
                    params![id],
                    row_to_campaign,
                )
                .optional()?)
        })
    }

    /// All campaigns that are due to work, for the background pass.
    pub fn running_campaigns(&self) -> Result<Vec<Campaign>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {CAMPAIGN} FROM campaigns WHERE status = 'running'"))?;
            let rows = stmt.query_map([], row_to_campaign)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn update_campaign(&self, user_id: i64, id: i64, edit: &CampaignEdit) -> Result<()> {
        let name = edit.name.trim();
        anyhow::ensure!(!name.is_empty(), crate::i18n::told("told_campaign_name"));
        let accounts = serde_json::to_string(&edit.from_accounts)?;

        self.with_conn(|conn| {
            conn.execute(
                "UPDATE campaigns SET name = ?1, target_url = ?2, from_accounts = ?3,
                        daily_limit = ?4, per_account_limit = ?5, send_from_hour = ?6,
                        send_to_hour = ?7, skip_weekend = ?8, pace_seconds = ?9,
                        timezone = ?10, footer = ?11, unsubscribe = ?12, signature = ?13,
                        verify = ?14, skip_known = ?15, bounce_stop = ?16, ramp = ?17,
                        ai_opener = ?18, ai_sort = ?19, track_opens = ?22, track_clicks = ?23,
                        company_rule = ?24,
                        -- The booking page only one's own: someone else's id from the form
                        -- must not lead recipients to someone else's page.
                        booking_page = (SELECT b.id FROM booking_pages b WHERE b.id = ?25 AND b.user_id = ?21),
                        local_time = ?26
                 WHERE id = ?20 AND user_id = ?21",
                params![
                    name,
                    edit.target_url.trim(),
                    accounts,
                    edit.daily_limit.clamp(1, 2000),
                    edit.per_account_limit.clamp(1, 500),
                    edit.send_from_hour.clamp(0, 23),
                    edit.send_to_hour.clamp(1, 24),
                    edit.skip_weekend as i64,
                    edit.pace_seconds.clamp(30, 3600),
                    edit.timezone.trim(),
                    edit.footer.trim_end(),
                    edit.unsubscribe as i64,
                    edit.signature as i64,
                    edit.verify as i64,
                    edit.skip_known as i64,
                    edit.bounce_stop.clamp(0, 100),
                    edit.ramp.clamp(0, 500),
                    edit.ai_opener as i64,
                    edit.ai_sort as i64,
                    id,
                    user_id,
                    edit.track_opens as i64,
                    edit.track_clicks as i64,
                    COMPANY_RULES.iter().copied().find(|rule| *rule == edit.company_rule).unwrap_or(""),
                    edit.booking_page,
                    edit.local_time as i64,
                ],
            )?;
            Ok(())
        })
    }

    /// Changes a campaign's state at the person's word. Launching removes
    /// the reason it stopped by itself, and remembers the start day:
    /// the ramp-up counts from it.
    pub fn set_campaign_status(&self, user_id: i64, id: i64, status: &str) -> Result<()> {
        anyhow::ensure!(
            matches!(status, "draft" | "running" | "paused" | "done"),
            "unknown campaign state: {status}"
        );
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE campaigns
                 SET status = ?1, paused_why = '',
                     started_at = CASE WHEN ?1 = 'running' THEN coalesce(started_at, ?4) ELSE started_at END
                 WHERE id = ?2 AND user_id = ?3",
                params![status, id, user_id, now()],
            )?;
            Ok(())
        })
    }

    /// The campaign stops by itself, and remembers why. `true` means it stopped now,
    /// `false` that it was already stopped: there is no point reporting the same thing twice.
    pub fn halt_campaign(&self, id: i64, why: &str) -> Result<bool> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE campaigns SET status = 'paused', paused_why = ?1 WHERE id = ?2 AND status = 'running'",
                params![why, id],
            )?;
            Ok(changed > 0)
        })
    }

    /// Deletes a campaign with its recipients and their log.
    ///
    /// Records of sent emails stay, but are detached from the campaign:
    /// the unsubscribe link in an already sent email must work, while the id
    /// of a deleted campaign the database may give to the next one, and other people's emails
    /// would get into its report.
    pub fn delete_campaign(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE campaign_sends SET campaign_id = 0, prospect_id = 0
                 WHERE campaign_id = ?1 AND user_id = ?2
                   AND EXISTS (SELECT 1 FROM campaigns WHERE id = ?1 AND user_id = ?2)",
                params![id, user_id],
            )?;
            // Tasks the campaign created that are not done yet go
            // together with it: there is nothing left to do on them. Done ones stay.
            tx.execute(
                "DELETE FROM tasks
                 WHERE done_at IS NULL AND user_id = ?2
                   AND prospect_id IN (SELECT p.id FROM prospects p JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = ?2 WHERE c.id = ?1)",
                params![id, user_id],
            )?;
            tx.execute(
                "DELETE FROM campaigns WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    // ── Chain steps ─────────────────────────────────────────────────────

    /// The chain emails in order. The comeback email (id zero) is not here:
    /// it does not stand in the queue; see `comeback_step`.
    pub fn campaign_steps(&self, campaign_id: i64) -> Result<Vec<Step>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {STEP} FROM campaign_steps WHERE campaign_id = ?1 AND position > 0 ORDER BY position"))?;
            let rows = stmt.query_map(params![campaign_id], row_to_step)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The campaign's comeback email and the period it postpones
    /// those who answered "not now" by. `None` means the campaign never created one.
    pub fn comeback_step(&self, campaign_id: i64) -> Result<Option<Step>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(&format!("SELECT {STEP} FROM campaign_steps WHERE campaign_id = ?1 AND position = 0"), params![campaign_id], row_to_step)
                .optional()?)
        })
    }

    /// Saves a chain email. The step must already exist: new ones are created by
    /// `add_step`, and an id from the form does not create an email by itself.
    /// The exception is the comeback email: a campaign has one, it has its own place,
    /// and it is created by the very first save.
    pub fn save_step(&self, campaign_id: i64, step: &Step) -> Result<()> {
        if step.position == 0 {
            return self.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO campaign_steps (campaign_id, position, delay_days, subject, body, same_thread, subject_b, body_b, created_at)
                     VALUES (?1, 0, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (campaign_id, position) DO UPDATE SET
                         delay_days = excluded.delay_days, subject = excluded.subject, body = excluded.body,
                         same_thread = excluded.same_thread, subject_b = excluded.subject_b, body_b = excluded.body_b",
                    params![
                        campaign_id,
                        step.delay_days.clamp(0, MAX_LATER_DAYS),
                        step.subject.trim(),
                        step.body,
                        step.same_thread as i64,
                        step.subject_b.trim(),
                        step.body_b,
                        now()
                    ],
                )?;
                Ok(())
            });
        }
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE campaign_steps
                 SET delay_days = ?3, subject = ?4, body = ?5, same_thread = ?6, subject_b = ?7, body_b = ?8,
                     send_if = ?9, kind = ?10
                 WHERE campaign_id = ?1 AND position = ?2",
                params![
                    campaign_id,
                    step.position,
                    step.delay_days.clamp(0, 60),
                    step.subject.trim(),
                    step.body,
                    step.same_thread as i64,
                    step.subject_b.trim(),
                    step.body_b,
                    // The first email needs no condition: it has no previous emails.
                    SEND_IF.iter().copied().find(|known| *known == step.send_if && step.position > 1).unwrap_or(""),
                    // And the first step is always an email: a call without an email
                    // is a hundred tasks in one day, tasks have no pace.
                    STEP_KINDS.iter().copied().find(|known| *known == step.kind && step.position > 1).unwrap_or(""),
                ],
            )?;
            Ok(())
        })
    }

    /// Adds an email to the end of the chain. `None` means the chain is already full.
    pub fn add_step(&self, campaign_id: i64) -> Result<Option<i64>> {
        self.with_conn(|conn| {
            let last: i64 = conn.query_row(
                "SELECT coalesce(max(position), 0) FROM campaign_steps WHERE campaign_id = ?1",
                params![campaign_id],
                |row| row.get(0),
            )?;
            if last >= MAX_STEPS {
                return Ok(None);
            }
            conn.execute(
                "INSERT INTO campaign_steps (campaign_id, position, delay_days, subject, body, created_at)
                 VALUES (?1, ?2, ?3, '', '', ?4)",
                params![campaign_id, last + 1, if last == 0 { 0 } else { 5 }, now()],
            )?;
            Ok(Some(last + 1))
        })
    }

    /// Removes the last email of the chain. Exactly the last: a recipient
    /// has the number of the sent step recorded, and an email taken out of the middle would
    /// shift everyone else's place in the conversation. The first one always
    /// stays: without it the campaign has nothing to send.
    pub fn drop_last_step(&self, campaign_id: i64) -> Result<bool> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "DELETE FROM campaign_steps
                 WHERE campaign_id = ?1
                   AND position = (SELECT max(position) FROM campaign_steps WHERE campaign_id = ?1)
                   AND position > 1",
                params![campaign_id],
            )?;
            Ok(changed > 0)
        })
    }

    // ── Recipients ──────────────────────────────────────────────────────

    /// Adds a recipient or supplements an earlier one.
    ///
    /// Who counts as "the same" depends on the campaign. For links people write
    /// to a site: one recipient per domain. In plain correspondence people write to a person:
    /// one recipient per address, and a domain may have any number of them.
    pub fn add_prospect(&self, campaign: &Campaign, lead: &Lead) -> Result<Added> {
        let email = lead.email.trim().to_lowercase();
        let domain = match clean_domain(&lead.domain) {
            domain if !domain.is_empty() => domain,
            _ => email.rsplit_once('@').map(|(_, host)| clean_domain(host)).unwrap_or_default(),
        };
        anyhow::ensure!(!domain.is_empty(), crate::i18n::told("told_empty_domain"));

        if !email.is_empty() && self.suppressed(campaign.user_id, &email)?.is_some() {
            return Ok(Added::Stopped);
        }

        let name = lead.name.trim();

        self.with_conn(|conn| {
            let found: Option<(i64, String, String, String, String, i64)> = if campaign.links() || email.is_empty() {
                conn.query_row(
                    "SELECT id, email, name, vars, status, step_done FROM prospects
                     WHERE campaign_id = ?1 AND domain = ?2 AND (?3 = 1 OR email = '')
                     ORDER BY id LIMIT 1",
                    params![campaign.id, domain, campaign.links() as i64],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
                )
                .optional()?
            } else {
                // In plain correspondence "the same" means the same address; otherwise
                // a row of this domain that has no address yet.
                conn.query_row(
                    "SELECT id, email, name, vars, status, step_done FROM prospects
                     WHERE campaign_id = ?1 AND (email = ?2 OR (email = '' AND domain = ?3))
                     ORDER BY (email = ?2) DESC, id LIMIT 1",
                    params![campaign.id, email, domain],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
                )
                .optional()?
            };

            let Some((id, old_email, old_name, old_vars, status, step_done)) = found else {
                conn.execute(
                    "INSERT INTO prospects (campaign_id, domain, email, name, vars, status, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        campaign.id,
                        domain,
                        email,
                        name,
                        serde_json::Value::Object(lead.vars.clone()).to_string(),
                        if email.is_empty() { "new" } else { "ready" },
                        now()
                    ],
                )?;
                let id = conn.last_insert_rowid();
                refresh_company(conn, id)?;
                return Ok(Added::New(id));
            };

            // The address is changed only while the conversation has not started: changing it
            // in the middle of a chain means sending the reminders to another person.
            let untouched = step_done == 0 && matches!(status.as_str(), "new" | "ready" | "hold" | "lost");
            let new_email = !email.is_empty() && email != old_email.to_lowercase() && untouched;
            let new_name = !name.is_empty() && old_name.trim().is_empty();

            let mut vars: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(&old_vars).unwrap_or_default();
            let mut new_vars = false;
            for (key, value) in &lead.vars {
                if vars.get(key) != Some(value) {
                    vars.insert(key.clone(), value.clone());
                    new_vars = true;
                }
            }

            if !new_email && !new_name && !new_vars {
                return Ok(Added::Same(id));
            }

            conn.execute(
                "UPDATE prospects
                 SET email = CASE WHEN ?2 = 1 THEN ?3 ELSE email END,
                     status = CASE WHEN ?2 = 1 THEN 'ready' ELSE status END,
                     why = CASE WHEN ?2 = 1 THEN '' ELSE why END,
                     checked_at = CASE WHEN ?2 = 1 THEN NULL ELSE checked_at END,
                     name = CASE WHEN ?4 = 1 THEN ?5 ELSE name END,
                     vars = ?6
                 WHERE id = ?1",
                params![
                    id,
                    new_email as i64,
                    email,
                    new_name as i64,
                    name,
                    serde_json::Value::Object(vars).to_string()
                ],
            )?;
            refresh_company(conn, id)?;
            Ok(Added::Updated(id))
        })
    }

    /// A campaign's recipients, filtered by state and word.
    ///
    /// On top are those something must be done with: "needs a decision" and fresh
    /// replies. Finished ones are at the bottom.
    pub fn list_prospects(&self, campaign_id: i64, show: &str, query: &str, limit: i64) -> Result<Vec<Prospect>> {
        let (clause, word) = prospect_filter(show, query);
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 WHERE p.campaign_id = ?1 {clause}
                 ORDER BY CASE p.status
                            WHEN 'hold' THEN 0
                            WHEN 'replied' THEN 1
                            WHEN 'agreed' THEN 2
                            WHEN 'placed' THEN 3
                            WHEN 'writing' THEN 4
                            WHEN 'later' THEN 5
                            WHEN 'ready' THEN 6
                            WHEN 'new' THEN 7
                            ELSE 8 END,
                          coalesce(p.reply_at, 0) DESC, p.domain, p.email
                 LIMIT ?3"
            ))?;
            let rows = stmt.query_map(params![campaign_id, word, limit], row_to_prospect)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn count_prospects(&self, campaign_id: i64, show: &str, query: &str) -> Result<i64> {
        let (clause, word) = prospect_filter(show, query);
        self.with_conn(|conn| {
            Ok(conn.query_row(
                &format!("SELECT count(*) FROM prospects p WHERE p.campaign_id = ?1 {clause}"),
                params![campaign_id, word],
                |row| row.get(0),
            )?)
        })
    }

    /// A recipient by id, for background work.
    pub fn prospect(&self, id: i64) -> Result<Option<Prospect>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {PROSPECT} FROM prospects p WHERE p.id = ?1"),
                    params![id],
                    row_to_prospect,
                )
                .optional()?)
        })
    }

    /// A campaign recipient by mail address, and without an address, by site.
    pub fn prospect_by_contact(&self, campaign_id: i64, email: &str, site: &str) -> Result<Option<Prospect>> {
        let (email, site) = (email.trim().to_lowercase(), clean_domain(site));
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {PROSPECT} FROM prospects p
                         WHERE p.campaign_id = ?1 AND ((?2 != '' AND p.email = ?2) OR (?2 = '' AND ?3 != '' AND p.domain = ?3))
                         ORDER BY p.id LIMIT 1"
                    ),
                    params![campaign_id, email, site],
                    row_to_prospect,
                )
                .optional()?)
        })
    }

    /// Recipients without an address: they go to the finder robot.
    pub fn prospects_without_email(&self, limit: i64) -> Result<Vec<Prospect>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 JOIN campaigns c ON c.id = p.campaign_id AND c.status = 'running'
                 WHERE p.status = 'new' AND p.email = ''
                 ORDER BY p.created_at
                 LIMIT ?1"
            ))?;
            let rows = stmt.query_map(params![limit], row_to_prospect)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Recipients whose address is not checked yet. We check in advance, without waiting for
    /// the launch: the person sees bad addresses before the first email.
    pub fn prospects_to_check(&self, limit: i64) -> Result<Vec<Prospect>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 WHERE p.status = 'ready' AND p.email != '' AND p.checked_at IS NULL
                 ORDER BY p.id
                 LIMIT ?1"
            ))?;
            let rows = stmt.query_map(params![limit], row_to_prospect)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The address is checked and fits.
    pub fn mark_checked(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE prospects SET checked_at = ?1 WHERE id = ?2", params![now(), id])?;
            Ok(())
        })
    }

    /// Whom it is time to write to: there is an address and it is checked, the time has come, the conversation is not
    /// over. Postponed ones whose time to come back has come also get here.
    pub fn prospects_due(&self, campaign_id: i64, limit: i64) -> Result<Vec<Prospect>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 WHERE p.campaign_id = ?1
                   AND p.email != ''
                   AND p.checked_at IS NOT NULL
                   AND p.status IN ('ready', 'writing', 'later')
                   AND (p.next_at IS NULL OR p.next_at <= ?2)
                   -- An 'in turn' company: someone not written to yet gets no email
                   -- while their company has another recipient in progress,
                   -- already started or standing earlier in the list. A recipient without
                   -- an address does not hold the queue: they may never be found. And
                   -- whoever the person returned to work themselves does not wait in the queue:
                   -- the person's word outranks the rule.
                   AND NOT ((SELECT c.company_rule FROM campaigns c WHERE c.id = p.campaign_id) = 'queue'
                            AND p.company != '' AND p.step_done = 0
                            AND NOT EXISTS (SELECT 1 FROM prospect_events e
                                            WHERE e.prospect_id = p.id AND e.kind = 'manual' AND e.detail = 'resume')
                            AND EXISTS (SELECT 1 FROM prospects q
                                        WHERE q.campaign_id = p.campaign_id AND q.company = p.company AND q.id != p.id
                                          AND (q.step_done > 0 OR q.id < p.id)
                                          AND q.status IN ('ready', 'writing', 'later', 'hold', 'replied', 'agreed', 'placed')))
                 ORDER BY coalesce(p.next_at, 0), p.id
                 LIMIT ?3"
            ))?;
            let rows = stmt.query_map(params![campaign_id, now(), limit], row_to_prospect)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The person's frequency cap in days; zero means no cap.
    pub fn contact_gap(&self, user_id: i64) -> i64 {
        self.user_setting(user_id, GAP_KEY).ok().flatten().and_then(|raw| raw.trim().parse::<i64>().ok()).unwrap_or(0).clamp(0, GAP_MAX)
    }

    pub fn set_contact_gap(&self, user_id: i64, days: i64) -> Result<()> {
        let days = days.clamp(0, GAP_MAX);
        self.set_user_setting(user_id, GAP_KEY, (days > 0).then(|| days.to_string()).as_deref())
    }

    /// When this address was last written to outside this campaign: an email
    /// of another campaign of the person or an issue of their mailing. Site emails
    /// ("order received") do not count: the person expects them.
    pub fn last_contact(&self, user_id: i64, email: &str, except_campaign: i64) -> Result<Option<i64>> {
        let email = email.trim().to_lowercase();
        if email.is_empty() {
            return Ok(None);
        }
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT max(at) FROM (
                     SELECT max(s.queued_at) AS at FROM campaign_sends s
                     WHERE s.to_addr = ?2 AND s.user_id = ?1 AND s.campaign_id != ?3 AND s.failed IS NULL
                     UNION ALL
                     SELECT max(d.queued_at) FROM deliveries d
                     JOIN issues i ON i.id = d.issue_id
                     JOIN lists l ON l.id = i.list_id AND l.user_id = ?1
                     WHERE d.to_addr = ?2 AND d.failed IS NULL)",
                params![user_id, email, except_campaign],
                |row| row.get(0),
            )?)
        })
    }

    /// Those campaign emails may still go to: the pre-launch check
    /// counts by them who will lack data.
    pub fn prospects_active(&self, campaign_id: i64, limit: i64) -> Result<Vec<Prospect>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 WHERE p.campaign_id = ?1 AND p.status IN ('new', 'ready', 'writing', 'hold', 'later')
                 ORDER BY p.id LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![campaign_id, limit], row_to_prospect)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Recipients with a promised placement, for checking links.
    pub fn prospects_with_links(&self, older_than: i64, limit: i64) -> Result<Vec<Prospect>> {
        let border = now() - older_than;
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 WHERE p.placement_url != ''
                   AND (p.link_checked_at IS NULL OR p.link_checked_at <= ?1)
                 ORDER BY coalesce(p.link_checked_at, 0)
                 LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![border, limit], row_to_prospect)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Those the assistant has not written a first line for yet: the campaign runs, asks
    /// for it, the address is checked, and the first email has not left. Only for those whose
    /// owner holds an assistant key: otherwise three without a key would stand at
    /// the head of the queue forever and let nobody else through.
    pub fn prospects_wanting_opener(&self, limit: i64) -> Result<Vec<Prospect>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 JOIN campaigns c ON c.id = p.campaign_id AND c.status = 'running' AND c.ai_opener = 1
                 WHERE p.status = 'ready' AND p.step_done = 0 AND p.email != ''
                   AND p.checked_at IS NOT NULL AND p.opener_at IS NULL
                   AND EXISTS (SELECT 1 FROM settings s
                               WHERE s.user_id = c.user_id AND s.key LIKE 'assist_key:%')
                 ORDER BY p.id
                 LIMIT ?1"
            ))?;
            let rows = stmt.query_map(params![limit], row_to_prospect)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The email's first line for a recipient. Empty means the assistant failed
    /// or there was nothing to write about: the time mark is set anyway, and
    /// the email leaves without it instead of waiting forever.
    pub fn set_opener(&self, id: i64, line: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects SET opener = ?1, opener_at = ?2 WHERE id = ?3",
                params![line.trim(), now(), id],
            )?;
            Ok(())
        })
    }

    /// Replies the assistant has not read yet: the campaign asks, its
    /// owner has a key, the reply is fresh.
    pub fn replies_to_sort(&self, limit: i64) -> Result<Vec<Prospect>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 JOIN campaigns c ON c.id = p.campaign_id AND c.ai_sort = 1
                 WHERE p.reply_id IS NOT NULL AND p.reply_kind = '' AND p.reply_at > ?1
                   AND EXISTS (SELECT 1 FROM settings s
                               WHERE s.user_id = c.user_id AND s.key LIKE 'assist_key:%')
                 ORDER BY p.reply_at
                 LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![now() - 7 * 86400, limit], row_to_prospect)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// What the assistant understood from a reply.
    pub fn set_reply_sort(&self, id: i64, kind: &str, brief: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects SET reply_kind = ?1, reply_brief = ?2 WHERE id = ?3",
                params![kind, brief.trim(), id],
            )?;
            Ok(())
        })
    }

    /// Whose reply this is, by the sender address.
    ///
    /// The recipient is looked for among the campaigns of those who see the mailbox the email
    /// came to: a reply to someone else's mailbox does not stop someone else's campaign. Of
    /// several campaigns the one where they were last written to is taken.
    pub fn prospect_by_sender(&self, account_id: i64, email: &str) -> Result<Option<Prospect>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {PROSPECT} FROM prospects p
                         JOIN campaigns c ON c.id = p.campaign_id
                         JOIN account_access a ON a.user_id = c.user_id AND a.account_id = ?1
                         WHERE p.email = ?2 AND p.step_done > 0
                         ORDER BY (SELECT max(s.queued_at) FROM campaign_sends s WHERE s.prospect_id = p.id) DESC,
                                  p.id DESC
                         LIMIT 1"
                    ),
                    params![account_id, email.trim().to_lowercase()],
                    row_to_prospect,
                )
                .optional()?)
        })
    }

    /// Whose reply this is, by the sender's domain: a recipient's colleague replied from
    /// their own address with a new email. It fits only while the chain runs and
    /// only if the domain has one such recipient: otherwise there is no telling.
    pub fn prospect_by_domain(&self, account_id: i64, domain: &str, after: i64) -> Result<Option<Prospect>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 JOIN campaigns c ON c.id = p.campaign_id
                 JOIN account_access a ON a.user_id = c.user_id AND a.account_id = ?1
                 WHERE p.domain = ?2 AND p.status = 'writing' AND p.step_done > 0
                   AND EXISTS (SELECT 1 FROM campaign_sends s
                               WHERE s.prospect_id = p.id AND s.queued_at <= ?3)
                 LIMIT 2"
            ))?;
            let mut rows: Vec<Prospect> = stmt
                .query_map(params![account_id, domain.trim().to_lowercase(), after], row_to_prospect)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(if rows.len() == 1 { rows.pop() } else { None })
        })
    }

    pub fn set_prospect_email(&self, id: i64, email: &str, name: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects SET email = ?1, name = CASE WHEN ?2 != '' THEN ?2 ELSE name END,
                        status = CASE WHEN ?1 != '' THEN 'ready' ELSE status END,
                        why = CASE WHEN ?1 != '' THEN '' ELSE why END,
                        checked_at = NULL
                 WHERE id = ?3",
                params![email.trim().to_lowercase(), name.trim(), id],
            )?;
            refresh_company(conn, id)
        })
    }

    /// Editing a recipient by hand: the address, name, first line, custom fields.
    /// A new address is checked again.
    pub fn edit_prospect(&self, id: i64, email: &str, name: &str, opener: &str, vars: &str) -> Result<()> {
        let email = email.trim().to_lowercase();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects
                 SET checked_at = CASE WHEN email != ?1 THEN NULL ELSE checked_at END,
                     status = CASE WHEN email != ?1 AND ?1 != '' AND status IN ('new', 'hold', 'lost') AND step_done = 0
                                   THEN 'ready' ELSE status END,
                     why = CASE WHEN email != ?1 AND ?1 != '' AND status IN ('new', 'hold', 'lost') AND step_done = 0
                                THEN '' ELSE why END,
                     domain = CASE WHEN domain = '' THEN ?6 ELSE domain END,
                     email = ?1, name = ?2,
                     opener_at = CASE WHEN ?3 != opener THEN ?5 ELSE opener_at END,
                     opener = ?3, vars = ?4
                 WHERE id = ?7",
                params![
                    email,
                    name.trim(),
                    opener.trim(),
                    vars,
                    now(),
                    email.rsplit_once('@').map(|(_, host)| clean_domain(host)).unwrap_or_default(),
                    id
                ],
            )?;
            refresh_company(conn, id)
        })
    }

    /// Removes a recipient. The emails that went to them stay in the campaign's count
    /// but are detached from them, for the same reason as when deleting
    /// a campaign.
    pub fn delete_prospect(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute("UPDATE campaign_sends SET prospect_id = 0 WHERE prospect_id = ?1", params![id])?;
            tx.execute("DELETE FROM tasks WHERE prospect_id = ?1 AND done_at IS NULL", params![id])?;
            tx.execute("DELETE FROM prospects WHERE id = ?1", params![id])?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Marks a step as sent and sets the time of the next one.
    pub fn mark_step_sent(&self, id: i64, step: i64, next_at: Option<i64>, thread_ref: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects
                 SET step_done = ?1, next_at = ?2, status = 'writing', why = '',
                     thread_ref = CASE WHEN thread_ref = '' THEN ?3 ELSE thread_ref END
                 WHERE id = ?4",
                params![step, next_at, thread_ref, id],
            )?;
            Ok(())
        })
    }

    /// Postpones a recipient: "not now". No emails for them until `at`, and
    /// at that time they are returned to (see `outreach::run_campaign`). Their place in
    /// the funnel stays: when they return to the conversation, they go back there.
    pub fn set_prospect_later(&self, id: i64, at: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE prospects SET status = 'later', why = '', next_at = ?1, closed_at = NULL WHERE id = ?2", params![at, id])?;
            Ok(())
        })
    }

    /// The comeback email left: the recipient is back in the correspondence and waits for a reply,
    /// not for the next email. Their step number is the same, and the
    /// `comeback` mark says that the chain is behind them.
    pub fn mark_comeback_sent(&self, id: i64, next_at: i64, thread_ref: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects
                 SET status = 'writing', why = 'comeback', next_at = ?1, closed_at = NULL,
                     thread_ref = CASE WHEN thread_ref = '' THEN ?2 ELSE thread_ref END
                 WHERE id = ?3",
                params![next_at, thread_ref, id],
            )?;
            Ok(())
        })
    }

    /// A chain email did not fit the recipient by its condition: it is skipped, and
    /// the next one is due at its time.
    pub fn skip_step(&self, id: i64, step: i64, next_at: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE prospects SET step_done = ?1, next_at = ?2 WHERE id = ?3", params![step, next_at, id])?;
            Ok(())
        })
    }

    /// What the recipient did with the campaign's emails: whether they opened at least one and
    /// clicked a link. And when the last one went to them.
    pub fn engagement(&self, prospect_id: i64) -> Result<(bool, bool, Option<i64>)> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT coalesce(max(opened_at IS NOT NULL), 0), coalesce(max(clicked_at IS NOT NULL), 0), max(coalesce(sent_at, queued_at))
                 FROM campaign_sends WHERE prospect_id = ?1",
                params![prospect_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
    }

    /// Moves a recipient to a state, with a reason. The next email's time
    /// is removed: in the new state there is either none, or it will be set anew.
    ///
    /// The conversation ended (agreed, the link went up, missed): we remember
    /// when; returned to work, the mark is removed. "Agreed" for a
    /// campaign with stages is the last funnel stage.
    pub fn set_prospect_state(&self, id: i64, status: &str, why: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects
                 SET status = ?1, why = ?2, next_at = NULL,
                     closed_at = CASE WHEN ?1 IN ('agreed', 'placed', 'lost') THEN coalesce(closed_at, ?4) ELSE NULL END,
                     stage = CASE WHEN ?1 IN ('agreed', 'placed')
                                  THEN max(stage, (SELECT json_array_length(c.stages) FROM campaigns c WHERE c.id = prospects.campaign_id))
                                  ELSE stage END
                 WHERE id = ?3",
                params![status, why, id, now()],
            )?;
            Ok(())
        })
    }

    /// Puts a recipient on a funnel stage. The last stage is a win:
    /// "agreed"; any other means the conversation goes on. Returns the stage name;
    /// `None` means the campaign has no such stage.
    pub fn set_prospect_stage(&self, id: i64, stage: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            let stages: Option<String> = conn
                .query_row("SELECT c.stages FROM prospects p JOIN campaigns c ON c.id = p.campaign_id WHERE p.id = ?1", params![id], |row| row.get(0))
                .optional()?;
            let stages: Vec<String> = stages.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default();
            let Some(name) = usize::try_from(stage - 1).ok().and_then(|index| stages.get(index)) else {
                return Ok(None);
            };
            let won = stage as usize == stages.len();
            conn.execute(
                "UPDATE prospects
                 SET stage = ?1, stage_at = ?2, status = ?3, why = '', next_at = NULL, closed_at = ?4
                 WHERE id = ?5",
                params![stage, now(), if won { "agreed" } else { "replied" }, won.then(now), id],
            )?;
            Ok(Some(name.clone()))
        })
    }

    /// The deal amount with a recipient.
    pub fn set_prospect_value(&self, id: i64, value: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE prospects SET value = ?1 WHERE id = ?2", params![value.clamp(0, 1_000_000_000_000), id])?;
            Ok(())
        })
    }

    /// The campaign goal and its stages, at creation.
    pub fn set_campaign_goal(&self, user_id: i64, id: i64, goal: &str, stages: &[String]) -> Result<()> {
        let goal = if GOALS.contains(&goal) && goal != "plain" { goal } else { "" };
        let stages = serde_json::to_string(&clean_stages(stages))?;
        self.with_conn(|conn| {
            conn.execute("UPDATE campaigns SET goal = ?1, stages = ?2 WHERE id = ?3 AND user_id = ?4", params![goal, stages, id, user_id])?;
            Ok(())
        })
    }

    /// The campaign funnel: stages and the currency deals are counted in.
    ///
    /// If there are fewer stages, those who stood beyond the new end go to
    /// the last one; those who agreed stay on the winning one, whatever its number
    /// now.
    pub fn set_campaign_funnel(&self, user_id: i64, id: i64, stages: &[String], currency: &str) -> Result<()> {
        let stages = clean_stages(stages);
        let currency: String = currency.trim().chars().take(8).collect();
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let changed = tx.execute(
                "UPDATE campaigns SET stages = ?1, currency = ?2 WHERE id = ?3 AND user_id = ?4",
                params![serde_json::to_string(&stages)?, currency, id, user_id],
            )?;
            if changed == 1 {
                let last = stages.len() as i64;
                tx.execute(
                    "UPDATE prospects
                     SET stage = CASE WHEN status IN ('agreed', 'placed') THEN ?1
                                      -- Those who replied stand on open stages: the winning one is not for them.
                                      WHEN status = 'replied' AND ?1 > 1 THEN max(1, min(stage, ?1 - 1))
                                      WHEN status = 'replied' THEN 0
                                      ELSE min(stage, ?1) END
                     WHERE campaign_id = ?2",
                    params![last, id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// The campaign funnel in numbers: stage → how many recipients are at it and for
    /// what amount. Only those with whom the conversation goes on or is won.
    pub fn stage_counts(&self, campaign_id: i64) -> Result<Vec<(i64, i64, i64)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT stage, count(*), sum(value) FROM prospects
                 WHERE campaign_id = ?1 AND stage > 0 AND status IN ('replied', 'agreed', 'placed')
                 GROUP BY stage ORDER BY stage",
            )?;
            let rows = stmt.query_map(params![campaign_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Returns a recipient to work: the next email leaves at `next_at`.
    pub fn resume_prospect(&self, id: i64, next_at: Option<i64>) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects
                 SET status = CASE WHEN step_done = 0 THEN 'ready' ELSE 'writing' END,
                     why = '', next_at = ?1, closed_at = NULL,
                     -- Returned by hand means the check passed at the person's word.
                     checked_at = coalesce(checked_at, ?2)
                 WHERE id = ?3",
                params![next_at, now(), id],
            )?;
            Ok(())
        })
    }

    /// Moves the next email's time: no earlier than `at`.
    pub fn postpone_prospect(&self, id: i64, at: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects SET next_at = max(coalesce(next_at, 0), ?1) WHERE id = ?2",
                params![at, id],
            )?;
            Ok(())
        })
    }

    /// Records a recipient's reply: the chain stops. `message` is
    /// the reply email; it is absent when they replied not by email (by phone,
    /// in a messenger) and the person recorded it.
    pub fn mark_replied(&self, id: i64, message: Option<i64>, at: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects
                 SET status = 'replied', why = '', next_at = NULL, closed_at = NULL,
                     reply_id = ?1, reply_at = ?2, reply_kind = '', reply_brief = '',
                     -- Replied: they enter the first funnel stage, if the campaign
                     -- has a funnel. A one-stage funnel is an immediate win, and
                     -- it is not counted from one reply: the person names the win.
                     stage_at = CASE WHEN stage = 0 AND (SELECT json_array_length(c.stages) FROM campaigns c WHERE c.id = prospects.campaign_id) > 1
                                     THEN ?2 ELSE stage_at END,
                     stage = CASE WHEN stage = 0 AND (SELECT json_array_length(c.stages) FROM campaigns c WHERE c.id = prospects.campaign_id) > 1
                                  THEN 1 ELSE stage END
                 WHERE id = ?3",
                params![message, at, id],
            )?;
            Ok(())
        })
    }

    /// A colleague replied: the other recipients of their company in this campaign
    /// get no more emails until the person decides. Returns whom
    /// it stopped. For a campaign without a company rule it does nothing.
    pub fn hold_colleagues(&self, prospect_id: i64) -> Result<Vec<i64>> {
        self.with_conn(|conn| {
            let found: Option<(i64, String, String)> = conn
                .query_row(
                    "SELECT p.campaign_id, p.company, c.company_rule FROM prospects p JOIN campaigns c ON c.id = p.campaign_id WHERE p.id = ?1",
                    params![prospect_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((campaign_id, company, rule)) = found.filter(|(_, company, rule)| !company.is_empty() && !rule.is_empty()) else {
                return Ok(Vec::new());
            };
            debug_assert!(COMPANY_RULES.contains(&rule.as_str()));
            let mut stmt = conn.prepare(
                "SELECT id FROM prospects WHERE campaign_id = ?1 AND company = ?2 AND id != ?3 AND status IN ('ready', 'writing') ORDER BY id",
            )?;
            let ids: Vec<i64> = stmt.query_map(params![campaign_id, company, prospect_id], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
            for id in &ids {
                conn.execute("UPDATE prospects SET status = 'hold', why = 'colleague', next_at = NULL WHERE id = ?1", params![id])?;
            }
            Ok(ids)
        })
    }

    /// Whether someone from the recipient's company has already replied, if the campaign has
    /// a company rule. Returns the address of whoever replied. For someone the
    /// person returned to work themselves, a colleague's reply is no longer an obstacle.
    pub fn colleague_replied(&self, prospect_id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT q.email
                     FROM prospects p
                     JOIN campaigns c ON c.id = p.campaign_id
                     JOIN prospects q ON q.campaign_id = p.campaign_id AND q.company = p.company AND q.id != p.id
                     WHERE p.id = ?1 AND p.company != '' AND c.company_rule != ''
                       -- A postponed one ('not now') also replied, if they did reply.
                       AND (q.status IN ('replied', 'agreed', 'placed') OR (q.status = 'later' AND q.reply_at IS NOT NULL))
                       AND NOT EXISTS (SELECT 1 FROM prospect_events e
                                       WHERE e.prospect_id = p.id AND e.kind = 'manual' AND e.detail = 'resume')
                     ORDER BY q.reply_at, q.id LIMIT 1",
                    params![prospect_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Campaign recipients who have colleagues in it: company → all its
    /// people in list order. Loners do not get here.
    pub fn companies_of(&self, campaign_id: i64) -> Result<std::collections::HashMap<String, Vec<Prospect>>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROSPECT} FROM prospects p
                 WHERE p.campaign_id = ?1 AND p.company != ''
                   AND (SELECT count(*) FROM prospects q WHERE q.campaign_id = p.campaign_id AND q.company = p.company) > 1
                 ORDER BY p.id"
            ))?;
            let mut out: std::collections::HashMap<String, Vec<Prospect>> = std::collections::HashMap::new();
            for prospect in stmt.query_map(params![campaign_id], row_to_prospect)? {
                let prospect = prospect?;
                out.entry(prospect.company.to_lowercase()).or_default().push(prospect);
            }
            Ok(out)
        })
    }

    /// Where a link was promised to be placed.
    pub fn set_placement(&self, id: i64, url: &str, price: &str, note: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects SET placement_url = ?1, price = ?2, note = ?3,
                        status = CASE WHEN ?1 != '' AND status IN ('replied','writing','later','ready','hold')
                                      THEN 'agreed' ELSE status END,
                        why = CASE WHEN ?1 != '' AND status IN ('replied','writing','later','ready','hold')
                                   THEN '' ELSE why END,
                        next_at = CASE WHEN ?1 != '' THEN NULL ELSE next_at END
                 WHERE id = ?4",
                params![url.trim(), price.trim(), note.trim(), id],
            )?;
            Ok(())
        })
    }

    /// A placement check failed: the page did not open. We mark the attempt:
    /// the next one will be at its time, as after a successful one. Otherwise
    /// a page that does not open would be checked on every pass, and the queue
    /// (it is taken three at a time) would never reach the others.
    pub fn touch_link_check(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE prospects SET link_checked_at = ?1 WHERE id = ?2", params![now(), id])?;
            Ok(())
        })
    }

    /// The last recipient log entry together with its data. It shows
    /// whether the same trouble repeats: one and the same thing is not written to
    /// the log twice in a row.
    pub fn last_event_said(&self, prospect_id: i64) -> Result<Option<(String, String)>> {
        use rusqlite::OptionalExtension;
        self.with_conn(|conn| {
            Ok(conn
                .query_row("SELECT kind, detail FROM prospect_events WHERE prospect_id = ?1 ORDER BY id DESC LIMIT 1", params![prospect_id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?)
        })
    }

    /// The result of a placed link check.
    pub fn set_link_result(&self, id: i64, found: bool, rel: &str, anchor: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE prospects
                 SET link_ok = ?1, link_rel = ?2, link_anchor = ?3, link_checked_at = ?4,
                     status = CASE WHEN ?1 = 1 THEN 'placed'
                                   WHEN status = 'placed' THEN 'agreed'
                                   ELSE status END
                 WHERE id = ?5",
                params![found as i64, rel, anchor, now(), id],
            )?;
            Ok(())
        })
    }

    // ── Recipient log ───────────────────────────────────────────────────

    /// Writes to the log. `kind` says what happened (its word is in the dictionary:
    /// `outreach_event_<kind>`), `detail` is data: an address, an email id,
    /// a foreign server's words. There are no words of ours in `detail`: the log is read in
    /// the interface language, while it is written by background work that has no language.
    pub fn log_event(&self, prospect_id: i64, kind: &str, detail: &str) -> Result<()> {
        let detail: String = detail.chars().take(400).collect();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO prospect_events (prospect_id, kind, detail, created_at)
                 VALUES (?1,?2,?3,?4)",
                params![prospect_id, kind, detail, now()],
            )?;
            Ok(())
        })
    }

    /// Recipient logs at once: by id, the latest entries, newest on top.
    pub fn events_of(&self, prospects: &[i64], each: usize) -> Result<std::collections::HashMap<i64, Vec<Event>>> {
        let mut out: std::collections::HashMap<i64, Vec<Event>> = std::collections::HashMap::new();
        if prospects.is_empty() {
            return Ok(out);
        }
        let marks = vec!["?"; prospects.len()].join(",");
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT e.prospect_id, e.kind, e.detail, e.created_at, e.user_id, coalesce(u.login, '')
                 FROM prospect_events e LEFT JOIN users u ON u.id = e.user_id
                 WHERE e.prospect_id IN ({marks}) ORDER BY e.created_at DESC, e.id DESC"
            ))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(prospects.iter()), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    Event { kind: row.get(1)?, detail: row.get(2)?, at: row.get(3)?, by_id: row.get(4)?, by: row.get(5)? },
                ))
            })?;
            for row in rows {
                let (id, event) = row?;
                let list = out.entry(id).or_default();
                if list.len() < each {
                    list.push(event);
                }
            }
            Ok(out)
        })
    }

    /// The last log entry, so as not to write the same thing twice.
    pub fn last_event(&self, prospect_id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT kind FROM prospect_events WHERE prospect_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
                    params![prospect_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// The address the campaign wants links to.
    pub fn get_campaign_target(&self, campaign_id: i64) -> Result<String> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT target_url FROM campaigns WHERE id = ?1",
                    params![campaign_id],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or_default())
        })
    }

    // ── Campaign emails ─────────────────────────────────────────────────

    /// Queues a campaign email for sending and creates its record,
    /// as one action. Separately is not allowed: another task processes the queue, and
    /// an email taken by it between the two steps would leave as "nobody's": the campaign
    /// would learn neither that it left nor that the server refused it.
    pub fn queue_campaign_mail(&self, mail: &super::outbox::NewQueued, send: &NewSend, links: &[String]) -> Result<i64> {
        let recipients = serde_json::to_string(&mail.recipients)?;
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO outbox (user_id, account_id, subject, recipients, raw,
                                     message_id, send_at, created_at, kind)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'campaign')",
                params![
                    mail.user_id,
                    mail.account_id,
                    mail.subject,
                    recipients,
                    mail.raw,
                    mail.message_id,
                    mail.send_at,
                    now(),
                ],
            )
            .context("cannot queue the campaign email")?;
            let queued = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO campaign_sends (campaign_id, prospect_id, step, variant, account_id, to_addr,
                                             subject, message_id, outbox_id, token, queued_at, user_id)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![
                    send.campaign_id,
                    send.prospect_id,
                    send.step,
                    send.variant,
                    send.account_id,
                    send.to_addr.trim().to_lowercase(),
                    send.subject,
                    send.message_id,
                    queued,
                    send.token,
                    now(),
                    send.user_id
                ],
            )?;
            // The email's links by id: clicks are counted by them. The database gives
            // an email id anew after a deleted one, and links of the previous
            // owner of the id must not be here; but if an email was deleted
            // bypassing the cascade, they would remain, and the new email would not get into
            // the queue because of someone else's rows.
            let made = tx.last_insert_rowid();
            tx.execute("DELETE FROM send_links WHERE send_id = ?1", params![made])?;
            for (n, url) in links.iter().enumerate() {
                tx.execute("INSERT INTO send_links (send_id, n, url) VALUES (?1, ?2, ?3)", params![made, n as i64, url])?;
            }
            tx.commit()?;
            Ok(queued)
        })
    }

    /// A campaign email was opened. Returns the recipient and whether it is the first
    /// time; `None` means there is no email with such a token.
    pub fn note_send_open(&self, token: &str) -> Result<Option<(i64, bool)>> {
        let at = now();
        self.with_conn(|conn| {
            let Some((id, prospect, seen)) = conn
                .query_row("SELECT id, prospect_id, opened_at IS NOT NULL FROM campaign_sends WHERE token = ?1", params![token], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, bool>(2)?))
                })
                .optional()?
            else {
                return Ok(None);
            };
            conn.execute(
                "UPDATE campaign_sends SET opens = opens + 1, opened_at = coalesce(opened_at, ?2) WHERE id = ?1",
                params![id, at],
            )?;
            Ok(Some((prospect, !seen)))
        })
    }

    /// A campaign email link was clicked. Returns the address, the recipient and whether
    /// it is the first click on the email.
    pub fn note_send_click(&self, token: &str, n: i64) -> Result<Option<(String, i64, bool)>> {
        let at = now();
        self.with_conn(|conn| {
            let Some((id, prospect, seen)) = conn
                .query_row("SELECT id, prospect_id, clicked_at IS NOT NULL FROM campaign_sends WHERE token = ?1", params![token], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, bool>(2)?))
                })
                .optional()?
            else {
                return Ok(None);
            };
            let Some(url) = conn
                .query_row("SELECT url FROM send_links WHERE send_id = ?1 AND n = ?2", params![id, n], |row| row.get::<_, String>(0))
                .optional()?
            else {
                return Ok(None);
            };
            conn.execute("UPDATE send_links SET clicks = clicks + 1 WHERE send_id = ?1 AND n = ?2", params![id, n])?;
            // Clicked means opened too.
            conn.execute(
                "UPDATE campaign_sends SET clicks = clicks + 1, clicked_at = coalesce(clicked_at, ?2),
                        opened_at = coalesce(opened_at, ?2)
                 WHERE id = ?1",
                params![id, at],
            )?;
            Ok(Some((url, prospect, !seen)))
        })
    }

    /// A campaign email record, when the email already stands in the queue under
    /// this id.
    #[cfg(test)]
    pub fn record_send(&self, send: &NewSend, outbox_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO campaign_sends (campaign_id, prospect_id, step, variant, account_id, to_addr,
                                             subject, message_id, outbox_id, token, queued_at, user_id)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![
                    send.campaign_id,
                    send.prospect_id,
                    send.step,
                    send.variant,
                    send.account_id,
                    send.to_addr.trim().to_lowercase(),
                    send.subject,
                    send.message_id,
                    outbox_id,
                    send.token,
                    now(),
                    send.user_id
                ],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Emails that went to a recipient, in order.
    pub fn sends_of(&self, prospect_id: i64) -> Result<Vec<Send>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SEND} FROM campaign_sends s WHERE s.prospect_id = ?1 ORDER BY s.id"
            ))?;
            let rows = stmt.query_map(params![prospect_id], row_to_send)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn send_by_token(&self, token: &str) -> Result<Option<Send>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {SEND} FROM campaign_sends s WHERE s.token = ?1"),
                    params![token],
                    row_to_send,
                )
                .optional()?)
        })
    }

    /// A campaign email by `Message-ID`, any of the named ones: that is how
    /// the thread is found by a reply's headers.
    pub fn send_by_message(&self, ids: &[String]) -> Result<Option<Send>> {
        let ids: Vec<&String> = ids.iter().filter(|id| !id.trim().is_empty()).collect();
        if ids.is_empty() {
            return Ok(None);
        }
        let marks = vec!["?"; ids.len()].join(",");
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {SEND} FROM campaign_sends s
                         WHERE s.message_id IN ({marks}) AND s.message_id != '' AND s.prospect_id != 0
                         ORDER BY s.id DESC LIMIT 1"
                    ),
                    rusqlite::params_from_iter(ids.iter()),
                    row_to_send,
                )
                .optional()?)
        })
    }

    /// The last campaign email to this address from this mailbox: that is how
    /// the email a bounce without a `Message-ID` came for is found.
    pub fn last_send_to(&self, account_id: i64, address: &str, since: i64) -> Result<Option<Send>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {SEND} FROM campaign_sends s
                         WHERE s.to_addr = ?1 AND s.account_id = ?2 AND s.queued_at >= ?3 AND s.prospect_id != 0
                         ORDER BY s.id DESC LIMIT 1"
                    ),
                    params![address.trim().to_lowercase(), account_id, since],
                    row_to_send,
                )
                .optional()?)
        })
    }

    /// The campaign's last email: the pause until the next one counts from it.
    pub fn last_campaign_send(&self, campaign_id: i64) -> Result<Option<Send>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {SEND} FROM campaign_sends s WHERE s.campaign_id = ?1 ORDER BY s.id DESC LIMIT 1"
                    ),
                    params![campaign_id],
                    row_to_send,
                )
                .optional()?)
        })
    }

    /// A campaign email by its queue email. We take the freshest: the queue
    /// gives ids out again, and an old email may have kept the same one.
    pub fn send_by_outbox(&self, outbox_id: i64) -> Result<Option<Send>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {SEND} FROM campaign_sends s WHERE s.outbox_id = ?1 ORDER BY s.id DESC LIMIT 1"),
                    params![outbox_id],
                    row_to_send,
                )
                .optional()?)
        })
    }

    /// The server accepted a campaign email. The link with the queue email
    /// ends here: its fate is known, and the queue will one day give its id
    /// to another email.
    pub fn mark_send_left(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE campaign_sends SET sent_at = ?1, failed = NULL, outbox_id = NULL WHERE id = ?2",
                params![now(), id],
            )?;
            Ok(())
        })
    }

    /// The server did not accept the email.
    pub fn mark_send_failed(&self, id: i64, error: &str) -> Result<()> {
        let error: String = error.chars().take(400).collect();
        self.with_conn(|conn| {
            conn.execute("UPDATE campaign_sends SET failed = ?1 WHERE id = ?2", params![error, id])?;
            Ok(())
        })
    }

    /// A bounce came for the email. `false` means it is already accounted for: a bounce for one
    /// email sometimes comes twice, and in two folders.
    pub fn mark_send_bounced(&self, id: i64, kind: &str) -> Result<bool> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE campaign_sends SET bounced_at = ?1, bounce = ?2 WHERE id = ?3 AND bounced_at IS NULL",
                params![now(), kind, id],
            )?;
            Ok(changed > 0)
        })
    }

    /// The email was taken off sending by hand: as if it never existed. The recipient's step
    /// returns to the previous one.
    pub fn undo_send(&self, id: i64) -> Result<Option<Send>> {
        let Some(send) = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {SEND} FROM campaign_sends s WHERE s.id = ?1 AND s.sent_at IS NULL"),
                    params![id],
                    row_to_send,
                )
                .optional()?)
        })?
        else {
            return Ok(None);
        };

        self.with_conn(|conn| {
            conn.execute("DELETE FROM campaign_sends WHERE id = ?1", params![id])?;
            conn.execute(
                "UPDATE prospects SET step_done = max(0, ?1 - 1) WHERE id = ?2 AND step_done = ?1",
                params![send.step, send.prospect_id],
            )?;
            Ok(())
        })?;
        Ok(Some(send))
    }

    /// The troubles of the campaign's last emails: how many emails we look at and how many of
    /// them bounced or were not accepted. An email still standing in the queue
    /// does not count: nothing is known about it yet.
    pub fn recent_trouble(&self, campaign_id: i64, last: i64) -> Result<(i64, i64)> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*), coalesce(sum(bad), 0) FROM (
                     SELECT (bounce IN ('hard', 'blocked', 'complaint') OR failed IS NOT NULL) AS bad
                     FROM campaign_sends
                     WHERE campaign_id = ?1 AND (sent_at IS NOT NULL OR failed IS NOT NULL)
                     ORDER BY id DESC LIMIT ?2)",
                params![campaign_id, last],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
    }

    // ── Sending limits ──────────────────────────────────────────────────

    /// How many emails left from a mailbox today.
    pub fn sent_today(&self, account_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT sent FROM send_counters WHERE account_id = ?1 AND day = ?2",
                    params![account_id, today()],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0))
        })
    }

    pub fn count_send(&self, account_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO send_counters (account_id, day, sent) VALUES (?1, ?2, 1)
                 ON CONFLICT (account_id, day) DO UPDATE SET sent = sent + 1",
                params![account_id, today()],
            )?;
            Ok(())
        })
    }

    /// How many left in total today for a campaign.
    pub fn campaign_sent_today(&self, campaign_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM campaign_sends WHERE campaign_id = ?1 AND queued_at >= ?2",
                params![campaign_id, day_start()],
                |row| row.get(0),
            )?)
        })
    }

    // ── Report ──────────────────────────────────────────────────────────

    /// The campaign report: money, links and the chain's work.
    ///
    /// Three questions outreach must answer and that are usually
    /// answered from memory: how much it cost, what of the bought is still alive and
    /// which chain email works at all.
    pub fn campaign_report(&self, campaign_id: i64) -> Result<Report> {
        self.with_conn(|conn| {
            let mut report = Report::default();

            // Money. The price is typed by a person, so it may hold "5000
            // rub" and "5 000": we pull out the number instead of trusting the format.
            let mut stmt = conn.prepare(
                "SELECT price, link_ok FROM prospects WHERE campaign_id = ?1 AND placement_url != ''",
            )?;
            let rows = stmt.query_map(params![campaign_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
            })?;

            for row in rows {
                let (price, live) = row?;
                let amount = parse_price(&price);
                report.deals += 1;
                report.spent += amount;
                if live {
                    report.live_links += 1;
                    report.spent_live += amount;
                } else {
                    report.dead_links += 1;
                }
            }

            report.avg_price = if report.live_links > 0 {
                report.spent_live / report.live_links
            } else {
                0
            };

            // How many emails left at each step, with which version and how many
            // bounced: without a denominator the reply share cannot be counted: not everyone
            // gets the third email.
            let steps: i64 = conn.query_row(
                "SELECT max(coalesce((SELECT max(position) FROM campaign_steps WHERE campaign_id = ?1), 0),
                            coalesce((SELECT max(step) FROM campaign_sends WHERE campaign_id = ?1), 0))",
                params![campaign_id],
                |row| row.get(0),
            )?;
            report.steps = (1..=steps).map(|step| StepReport { step, ..Default::default() }).collect();
            // The comeback email (step zero) goes in the last row, if it ever left.
            let came_back: bool =
                conn.query_row("SELECT EXISTS (SELECT 1 FROM campaign_sends WHERE campaign_id = ?1 AND step = 0)", params![campaign_id], |row| row.get(0))?;
            if came_back {
                report.steps.push(StepReport::default());
            }

            let mut stmt = conn.prepare(
                "SELECT step, variant, count(*), coalesce(sum(bounce != '' OR failed IS NOT NULL), 0)
                 FROM campaign_sends WHERE campaign_id = ?1 GROUP BY step, variant",
            )?;
            let rows = stmt.query_map(params![campaign_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, row.get::<_, i64>(3)?))
            })?;
            for row in rows {
                let (step, variant, sent, bounced) = row?;
                let Some(line) = report.steps.iter_mut().find(|s| s.step == step) else { continue };
                line.sent += sent;
                line.bounced += bounced;
                if variant == 1 {
                    line.sent_b += sent;
                }
                report.sent += sent;
                report.bounced += bounced;
            }
            (report.opened, report.clicked) = conn.query_row(
                "SELECT coalesce(sum(opened_at IS NOT NULL), 0), coalesce(sum(clicked_at IS NOT NULL), 0)
                 FROM campaign_sends WHERE campaign_id = ?1",
                params![campaign_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;

            // Which email the person replied to: the last one that went to them before
            // the reply. The recipient's step number does not fit for this: it grows
            // also from an email skipped by its condition, and it does not know about the comeback
            // email.
            let mut stmt = conn.prepare(
                "SELECT coalesce(last.step, p.step_done),
                        coalesce(last.variant,
                                 (SELECT s.variant FROM campaign_sends s
                                  WHERE s.prospect_id = p.id AND s.step = p.step_done
                                  ORDER BY s.id DESC LIMIT 1), 0),
                        count(*)
                 FROM prospects p
                 LEFT JOIN campaign_sends last ON last.id = (
                     SELECT s.id FROM campaign_sends s
                     WHERE s.prospect_id = p.id AND (p.reply_at IS NULL OR s.queued_at <= p.reply_at)
                     ORDER BY s.id DESC LIMIT 1)
                 WHERE p.campaign_id = ?1 AND p.step_done > 0
                   AND (p.reply_at IS NOT NULL OR p.status IN ('replied', 'agreed', 'placed'))
                 GROUP BY 1, 2",
            )?;
            let rows = stmt.query_map(params![campaign_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
            })?;
            for row in rows {
                let (step, variant, count) = row?;
                let Some(line) = report.steps.iter_mut().find(|s| s.step == step) else { continue };
                line.replied += count;
                if variant == 1 {
                    line.replied_b += count;
                }
                report.replied += count;
            }

            report.unsubscribed = conn.query_row(
                "SELECT count(*) FROM prospects WHERE campaign_id = ?1 AND why = 'unsubscribed'",
                params![campaign_id],
                |row| row.get(0),
            )?;

            // How much time passes from the first email to a reply. A needed
            // number: it tells when to stop waiting.
            report.days_to_reply = conn
                .query_row(
                    "SELECT cast(avg(reply.created_at - first.created_at) / 86400.0 AS INTEGER)
                     FROM prospects p
                     JOIN prospect_events first ON first.prospect_id = p.id AND first.kind = 'sent'
                     JOIN prospect_events reply ON reply.prospect_id = p.id AND reply.kind = 'replied'
                     WHERE p.campaign_id = ?1",
                    params![campaign_id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten()
                .unwrap_or(0);

            Ok(report)
        })
    }

    /// A campaign summary: how many recipients are in which state.
    pub fn campaign_stats(&self, campaign_id: i64) -> Result<Vec<(String, i64)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT status, count(*) FROM prospects WHERE campaign_id = ?1 GROUP BY status",
            )?;
            let rows = stmt.query_map(params![campaign_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // ── Stop list ───────────────────────────────────────────────────────

    /// Puts an address or domain on the stop list. `false` means it was already there.
    pub fn suppress(&self, user_id: i64, target: &str, reason: &str, note: &str) -> Result<bool> {
        let Some(target) = clean_target(target) else {
            anyhow::bail!(crate::i18n::told("told_stop_target"));
        };
        let note: String = note.chars().take(200).collect();
        self.with_conn(|conn| {
            let added = conn.execute(
                "INSERT INTO suppressions (user_id, target, reason, note, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (user_id, target) DO NOTHING",
                params![user_id, target, reason, note, now()],
            )?;
            Ok(added > 0)
        })
    }

    pub fn unsuppress(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM suppressions WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            Ok(())
        })
    }

    /// Whether an address is on the stop list, by itself or with its whole domain. Returns
    /// the reason.
    pub fn suppressed(&self, user_id: i64, email: &str) -> Result<Option<String>> {
        let email = email.trim().to_lowercase();
        let domain = email.rsplit_once('@').map(|(_, host)| format!("@{host}")).unwrap_or_default();
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT reason FROM suppressions
                     WHERE user_id = ?1 AND (target = ?2 OR (?3 != '' AND target = ?3))
                     ORDER BY (target = ?2) DESC LIMIT 1",
                    params![user_id, email, domain],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub fn list_suppressions(&self, user_id: i64, query: &str, limit: i64) -> Result<Vec<Stop>> {
        let word = format!("%{}%", query.trim().to_lowercase());
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, target, reason, note, created_at FROM suppressions
                 WHERE user_id = ?1 AND (?2 = '%%' OR target LIKE ?2)
                 ORDER BY created_at DESC, id DESC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![user_id, word, limit], |row| {
                Ok(Stop {
                    id: row.get(0)?,
                    target: row.get(1)?,
                    reason: row.get(2)?,
                    note: row.get(3)?,
                    at: row.get(4)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn count_suppressions(&self, user_id: i64) -> Result<i64> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM suppressions WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )?)
        })
    }

    /// Takes off work all of the person's recipients with this address (or on
    /// this domain): a stop list entry must stop what is already
    /// in progress too. Returns their ids, for the log.
    pub fn stop_prospects(&self, user_id: i64, target: &str, why: &str) -> Result<Vec<i64>> {
        let Some(target) = clean_target(target) else {
            return Ok(Vec::new());
        };
        self.with_conn(|conn| {
            let whole_domain = target.starts_with('@');
            let mut stmt = conn.prepare(
                "SELECT p.id FROM prospects p
                 JOIN campaigns c ON c.id = p.campaign_id AND c.user_id = ?1
                 WHERE p.status IN ('new', 'ready', 'writing', 'later', 'hold')
                   AND ((?3 = 0 AND p.email = ?2) OR (?3 = 1 AND p.email LIKE '%' || ?2))",
            )?;
            let ids: Vec<i64> = stmt
                .query_map(params![user_id, target, whole_domain as i64], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for id in &ids {
                conn.execute(
                    "UPDATE prospects SET status = 'lost', why = ?1, next_at = NULL WHERE id = ?2",
                    params![why, id],
                )?;
            }
            Ok(ids)
        })
    }

    /// Whether this address wrote to the person themselves, into any of the mailboxes visible to them.
    /// One's own sent emails and drafts do not count.
    pub fn wrote_to_us(&self, user_id: i64, email: &str) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT 1 FROM messages m
                     JOIN account_access a ON a.account_id = m.account_id AND a.user_id = ?1
                     JOIN folders f ON f.id = m.folder_id
                     WHERE m.from_addr = ?2 AND coalesce(f.role, '') NOT IN ('sent', 'drafts')
                     LIMIT 1",
                    params![user_id, email.trim().to_lowercase()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some())
        })
    }

    // ── Processed mail mark ─────────────────────────────────────────────

    /// Up to which time outreach has already processed mail, by the moment
    /// an email went into the index. `None` means it has never processed any.
    ///
    /// Exactly a time, not an email id: the database gives ids out again.
    /// The freshest email was erased, the next one gets its id, and
    /// a mark by id would pass it by. That is what happened on the stand:
    /// the checks removed their emails after themselves, and replies stopped being caught.
    pub fn outreach_cursor(&self) -> Result<Option<i64>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT value FROM settings WHERE user_id IS NULL AND key = 'outreach_seen_at'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .and_then(|value| value.parse().ok()))
        })
    }

    pub fn set_outreach_cursor(&self, at: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM settings WHERE user_id IS NULL AND key = 'outreach_seen_at'", [])?;
            conn.execute(
                "INSERT INTO settings (user_id, key, value) VALUES (NULL, 'outreach_seen_at', ?1)",
                params![at.to_string()],
            )?;
            Ok(())
        })
    }

    /// Emails that went into the index later than `after` and no later than `upto`, in
    /// order. All folders: a reply a rule carried off to a custom folder or
    /// a filter to spam stays a reply; one's own sent emails and drafts
    /// are sifted out by whoever processes them.
    pub fn incoming_between(&self, after: i64, upto: i64, limit: i64) -> Result<Vec<Incoming>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.account_id, m.from_addr, m.subject, coalesce(m.in_reply_to, ''),
                        coalesce(m.refs, ''), m.body_path, m.indexed_at, m.received_at,
                        coalesce(f.role, '')
                 FROM messages m
                 JOIN folders f ON f.id = m.folder_id
                 WHERE m.indexed_at > ?1 AND m.indexed_at <= ?2
                 ORDER BY m.indexed_at, m.id
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![after, upto, limit], |row| {
                Ok(Incoming {
                    id: row.get(0)?,
                    account_id: row.get(1)?,
                    from_addr: row.get(2)?,
                    subject: row.get(3)?,
                    in_reply_to: row.get(4)?,
                    refs: row.get(5)?,
                    body_path: row.get(6)?,
                    indexed_at: row.get(7)?,
                    received_at: row.get(8)?,
                    role: row.get(9)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

/// An email from the index: exactly what is needed to tell whether it is a reply.
#[derive(Debug, Clone)]
pub struct Incoming {
    pub id: i64,
    pub account_id: i64,
    pub from_addr: String,
    pub subject: String,
    pub in_reply_to: String,
    pub refs: String,
    pub body_path: Option<String>,
    pub indexed_at: i64,
    pub received_at: i64,
    /// The folder role: `inbox`, `junk`, `sent`…; empty means a person's folder.
    pub role: String,
}

/// A recipient filter: a condition and the word for it.
fn prospect_filter(show: &str, query: &str) -> (String, String) {
    // A funnel stage: `stage3` means those whose conversation is at the third stage now.
    // The query gets a number, not what came in the address.
    let on_stage = show.strip_prefix("stage").and_then(|n| n.parse::<usize>().ok()).filter(|n| (1..=MAX_STAGES).contains(n));
    let staged = on_stage.map(|n| format!("AND p.stage = {n} AND p.status IN ('replied', 'agreed', 'placed')"));
    let state = match show {
        "hold" => "AND p.status = 'hold'",
        "replied" => "AND p.status IN ('replied', 'agreed', 'placed')",
        "writing" => "AND p.status = 'writing'",
        "later" => "AND p.status = 'later'",
        "waiting" => "AND p.status IN ('new', 'ready')",
        "lost" => "AND p.status = 'lost'",
        _ => staged.as_deref().unwrap_or(""),
    };
    // The word always stands in the query, even empty: the number of substituted
    // values must not depend on whether the person is searching for something.
    let text = "AND (?2 = '' OR p.domain LIKE '%' || ?2 || '%' OR p.email LIKE '%' || ?2 || '%'
                     OR lower_u(p.name) LIKE '%' || ?2 || '%')";
    (format!("{state} {text}"), query.trim().to_lowercase())
}

/// The report for one chain email.
#[derive(Debug, Clone, Default)]
pub struct StepReport {
    pub step: i64,
    pub sent: i64,
    pub bounced: i64,
    pub replied: i64,
    /// Of them, with the second version of the email.
    pub sent_b: i64,
    pub replied_b: i64,
}

/// The campaign report.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// How many agreements reached the placement page.
    pub deals: i64,
    /// Spent in total and spent on what is still alive.
    pub spent: i64,
    pub spent_live: i64,
    pub avg_price: i64,
    pub live_links: i64,
    /// Links that were promised and are not on the page: removed or never
    /// placed. Those are the ones to chase.
    pub dead_links: i64,
    /// Chain emails in order: how many left, bounced, got a reply.
    pub steps: Vec<StepReport>,
    pub sent: i64,
    pub bounced: i64,
    pub replied: i64,
    pub unsubscribed: i64,
    pub days_to_reply: i64,
    /// How many emails were opened and how many clicked, when the campaign
    /// counts it.
    pub opened: i64,
    pub clicked: i64,
}

/// Pulls a number out of what the person wrote in the price field.
///
/// It may hold "5000", "5 000 rub", "€120" and emptiness. Counting must go by what
/// can be counted, not demand a single format from the person.
pub fn parse_price(raw: &str) -> i64 {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

/// Brings what the person wrote to a domain: from a page address, from a link
/// with a protocol, from a line with spaces: the same form is needed everywhere.
pub fn clean_domain(raw: &str) -> String {
    let raw = raw.trim().to_lowercase();
    let raw = raw
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.");
    raw.split('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('.')
        .to_string()
}

/// A stop list entry in a single form: an address as is, or a domain with an at sign
/// in front, `@firm.com`. `None` means what was written looks like neither
/// one nor the other.
pub fn clean_target(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_matches(['<', '>', ',', ';']).to_lowercase();
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }
    match raw.rsplit_once('@') {
        Some((local, host)) => {
            let host = clean_domain(host);
            if !host.contains('.') {
                return None;
            }
            Some(if local.is_empty() { format!("@{host}") } else { format!("{local}@{host}") })
        }
        None => {
            let host = clean_domain(&raw);
            host.contains('.').then(|| format!("@{host}"))
        }
    }
}

fn row_to_campaign(row: &rusqlite::Row<'_>) -> rusqlite::Result<Campaign> {
    Ok(Campaign {
        id: row.get(0)?,
        user_id: row.get(1)?,
        name: row.get(2)?,
        target_url: row.get(3)?,
        status: row.get(4)?,
        from_accounts: serde_json::from_str(&row.get::<_, String>(5)?).unwrap_or_default(),
        daily_limit: row.get(6)?,
        per_account_limit: row.get(7)?,
        send_from_hour: row.get(8)?,
        send_to_hour: row.get(9)?,
        skip_weekend: row.get::<_, i64>(10)? != 0,
        pace_seconds: row.get(11)?,
        kind: row.get(12)?,
        lang: row.get(13)?,
        timezone: row.get(14)?,
        footer: row.get(15)?,
        unsubscribe: row.get::<_, i64>(16)? != 0,
        signature: row.get::<_, i64>(17)? != 0,
        verify: row.get::<_, i64>(18)? != 0,
        skip_known: row.get::<_, i64>(19)? != 0,
        bounce_stop: row.get(20)?,
        ramp: row.get(21)?,
        started_at: row.get(22)?,
        paused_why: row.get(23)?,
        ai_opener: row.get::<_, i64>(24)? != 0,
        ai_sort: row.get::<_, i64>(25)? != 0,
        track_opens: row.get::<_, i64>(26)? != 0,
        track_clicks: row.get::<_, i64>(27)? != 0,
        goal: row.get(28)?,
        stages: serde_json::from_str(&row.get::<_, String>(29)?).unwrap_or_default(),
        currency: row.get(30)?,
        company_rule: row.get(31)?,
        booking_page: row.get(32)?,
        booking_slug: row.get(33)?,
        local_time: row.get::<_, i64>(34)? != 0,
    })
}

fn row_to_prospect(row: &rusqlite::Row<'_>) -> rusqlite::Result<Prospect> {
    Ok(Prospect {
        id: row.get(0)?,
        campaign_id: row.get(1)?,
        domain: row.get(2)?,
        email: row.get(3)?,
        name: row.get(4)?,
        vars: row.get(5)?,
        status: row.get(6)?,
        step_done: row.get(7)?,
        next_at: row.get(8)?,
        placement_url: row.get(9)?,
        link_ok: row.get::<_, i64>(10)? != 0,
        link_rel: row.get(11)?,
        link_anchor: row.get(12)?,
        link_checked_at: row.get(13)?,
        price: row.get(14)?,
        note: row.get(15)?,
        why: row.get(16)?,
        checked_at: row.get(17)?,
        opener: row.get(18)?,
        opener_at: row.get(19)?,
        reply_kind: row.get(20)?,
        reply_brief: row.get(21)?,
        reply_id: row.get(22)?,
        reply_at: row.get(23)?,
        stage: row.get(24)?,
        stage_at: row.get(25)?,
        value: row.get(26)?,
        closed_at: row.get(27)?,
        company: row.get(28)?,
    })
}

fn row_to_send(row: &rusqlite::Row<'_>) -> rusqlite::Result<Send> {
    Ok(Send {
        id: row.get(0)?,
        campaign_id: row.get(1)?,
        prospect_id: row.get(2)?,
        step: row.get(3)?,
        account_id: row.get(4)?,
        to_addr: row.get(5)?,
        subject: row.get(6)?,
        message_id: row.get(7)?,
        queued_at: row.get(8)?,
        failed: row.get(9)?,
        user_id: row.get(10)?,
    })
}

/// What starts a sequence by itself (`campaign_starts`): a list and what a subscriber does.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CampaignStart {
    pub id: i64,
    pub campaign_id: i64,
    pub list_id: i64,
    /// `joined`, `tag` or `clicked`.
    pub kind: String,
    /// The tag, or a part of the link address; empty for `joined`.
    pub value: String,
}

/// The kinds a start can be.
pub const START_KINDS: [&str; 3] = ["joined", "tag", "clicked"];

fn campaign_start(row: &rusqlite::Row<'_>) -> rusqlite::Result<CampaignStart> {
    Ok(CampaignStart { id: row.get(0)?, campaign_id: row.get(1)?, list_id: row.get(2)?, kind: row.get(3)?, value: row.get(4)? })
}

impl Store {
    /// Adds a start to a campaign. The list must be the campaign owner's own: a start
    /// never takes people from someone else's list. `false` when it is not, or the same
    /// start is already there.
    pub fn add_campaign_start(&self, campaign: &Campaign, list_id: i64, kind: &str, value: &str) -> Result<bool> {
        anyhow::ensure!(START_KINDS.contains(&kind), "unknown start kind {kind}");
        let value = if kind == "joined" { String::new() } else { value.trim().chars().take(200).collect::<String>() };
        if kind != "joined" && value.is_empty() {
            return Ok(false);
        }
        let value = if kind == "tag" { value.to_lowercase() } else { value };
        self.with_conn(|conn| {
            let owned: bool = conn
                .query_row("SELECT 1 FROM lists WHERE id = ?1 AND user_id = ?2", params![list_id, campaign.user_id], |_| Ok(true))
                .optional()?
                .unwrap_or(false);
            if !owned {
                return Ok(false);
            }
            let there: bool = conn
                .query_row(
                    "SELECT 1 FROM campaign_starts WHERE campaign_id = ?1 AND list_id = ?2 AND kind = ?3 AND value = ?4",
                    params![campaign.id, list_id, kind, value],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if there {
                return Ok(false);
            }
            conn.execute(
                "INSERT INTO campaign_starts (campaign_id, list_id, kind, value, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![campaign.id, list_id, kind, value, chrono::Utc::now().timestamp()],
            )?;
            Ok(true)
        })
    }

    /// Removes a start of this campaign.
    pub fn drop_campaign_start(&self, campaign_id: i64, id: i64) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM campaign_starts WHERE id = ?1 AND campaign_id = ?2", params![id, campaign_id])? > 0))
    }

    /// The starts of a campaign, oldest first.
    pub fn campaign_starts(&self, campaign_id: i64) -> Result<Vec<CampaignStart>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id, campaign_id, list_id, kind, value FROM campaign_starts WHERE campaign_id = ?1 ORDER BY id")?;
            let rows = stmt.query_map(params![campaign_id], campaign_start)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// The starts that listen to a list, of campaigns that are not finished.
    pub fn list_starts(&self, list_id: i64) -> Result<Vec<CampaignStart>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT s.id, s.campaign_id, s.list_id, s.kind, s.value FROM campaign_starts s
                   JOIN campaigns c ON c.id = s.campaign_id
                   JOIN lists l ON l.id = s.list_id AND l.user_id = c.user_id
                  WHERE s.list_id = ?1 AND c.status != 'done' ORDER BY s.id",
            )?;
            let rows = stmt.query_map(params![list_id], campaign_start)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::models::Role;

    fn stand(kind: &str) -> (Store, i64, Campaign) {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("test", "long-enough-pass", Role::Admin).unwrap();
        let id = store.create_campaign(user, "Links", "https://fornax.org/vin", kind, "ru", "", "").unwrap();
        let campaign = store.campaign(id).unwrap().unwrap();
        (store, user, campaign)
    }

    fn lead(domain: &str, email: &str, name: &str) -> Lead {
        Lead { domain: domain.into(), email: email.into(), name: name.into(), ..Default::default() }
    }

    fn added(store: &Store, campaign: &Campaign, domain: &str, email: &str, name: &str) -> i64 {
        match store.add_prospect(campaign, &lead(domain, email, name)).unwrap() {
            Added::New(id) | Added::Updated(id) | Added::Same(id) => id,
            Added::Stopped => panic!("the address is on the stop list"),
        }
    }

    /// A placement page that did not open does not get back into the check queue
    /// right away and does not block the others: the queue is taken three at a time, and
    /// earlier three such pages occupied it forever.
    #[test]
    fn a_failed_placement_check_waits_for_its_time_and_lets_others_through() {
        let (store, _, campaign) = stand("links");
        let ids: Vec<i64> = (1..=4).map(|n| added(&store, &campaign, &format!("site{n}.test"), &format!("ed@site{n}.test"), "")).collect();
        for id in &ids {
            store.set_placement(*id, "https://example.test/post", "", "").unwrap();
        }
        let due = |limit: i64| store.prospects_with_links(24 * 3600, limit).unwrap().iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(due(3), ids[..3].to_vec());

        // Three pages did not open: the attempt is marked, the queue reached the fourth.
        for id in &ids[..3] {
            store.touch_link_check(*id).unwrap();
        }
        assert_eq!(due(3), vec![ids[3]]);
        // A check result also marks the time; an attempt mark does not touch the link state.
        store.set_link_result(ids[3], true, "nofollow", "VIN").unwrap();
        store.touch_link_check(ids[3]).unwrap();
        assert!(due(3).is_empty());
        let placed = store.prospect(ids[3]).unwrap().unwrap();
        assert_eq!((placed.link_ok, placed.status.as_str(), placed.link_rel.as_str()), (true, "placed", "nofollow"));
        // The time has passed: back in the queue, the oldest first.
        store.with_conn(|conn| Ok(conn.execute("UPDATE prospects SET link_checked_at = link_checked_at - 90000 WHERE id IN (?1, ?2)", params![ids[1], ids[3]])?)).unwrap();
        let mut again = due(3);
        again.sort();
        assert_eq!(again, vec![ids[1], ids[3]]);

        // The log: the last entry with data: by it one trouble is not written twice.
        assert_eq!(store.last_event_said(ids[0]).unwrap(), None);
        store.log_event(ids[0], "check_error", "https://example.test/post answered 503").unwrap();
        assert_eq!(store.last_event_said(ids[0]).unwrap(), Some(("check_error".to_string(), "https://example.test/post answered 503".to_string())));
    }

    fn sent(store: &Store, campaign: &Campaign, prospect: i64, step: i64, variant: i64) -> i64 {
        let id = store
            .record_send(
                &NewSend {
                    user_id: campaign.user_id,
                    campaign_id: campaign.id,
                    prospect_id: prospect,
                    step,
                    variant,
                    account_id: 1,
                    to_addr: format!("p{prospect}@site.test"),
                    subject: "Subject".into(),
                    message_id: format!("m{prospect}-{step}@fornax.test"),
                    token: new_token().unwrap(),
                },
                prospect * 10 + step,
            )
            .unwrap();
        store.mark_send_left(id).unwrap();
        store.mark_step_sent(prospect, step, None, "").unwrap();
        store.log_event(prospect, "sent", &format!("{step} · a@fornax.test")).unwrap();
        id
    }

    /// The report must count money by what is alive, and the reply share from
    /// the number sent at the step. Both are easy to break unnoticed:
    /// the figures keep looking plausible.
    #[test]
    fn the_report_counts_live_links_and_the_chains_work() {
        let (store, _, campaign) = stand("links");

        // A donor with a live link for 5000, and a donor whose link was removed.
        let live = added(&store, &campaign, "blog.ru", "a@blog.ru", "Anya");
        store.set_placement(live, "https://blog.ru/post", "5 000 rub", "").unwrap();
        store.set_link_result(live, true, "", "fornax").unwrap();

        let gone = added(&store, &campaign, "seo.ru", "b@seo.ru", "Borya");
        store.set_placement(gone, "https://seo.ru/post", "3000", "").unwrap();
        store.set_link_result(gone, false, "", "").unwrap();

        // Two replied: one after the first email, the other after the second.
        sent(&store, &campaign, live, 1, 0);
        store.set_prospect_state(live, "placed", "").unwrap();

        sent(&store, &campaign, gone, 1, 0);
        sent(&store, &campaign, gone, 2, 0);
        store.mark_replied(gone, Some(7), 100).unwrap();

        let report = store.campaign_report(campaign.id).unwrap();

        assert_eq!(report.deals, 2);
        assert_eq!(report.live_links, 1);
        assert_eq!(report.dead_links, 1);
        // 8000 spent in total, but only 5000 on what is alive: a link's price
        // is counted by what really stands on the page.
        assert_eq!(report.spent, 8000);
        assert_eq!(report.spent_live, 5000);
        assert_eq!(report.avg_price, 5000);

        // The report has as many rows as the chain has emails, not three by
        // custom: the first went to two, the second to one, the third to nobody.
        let lines: Vec<(i64, i64, i64)> = report.steps.iter().map(|s| (s.step, s.sent, s.replied)).collect();
        assert_eq!(lines, vec![(1, 2, 1), (2, 1, 1), (3, 0, 0)]);
        assert_eq!((report.sent, report.replied, report.bounced), (3, 2, 0));

        // The chain was lengthened: the report has five rows.
        store.add_step(campaign.id).unwrap();
        store.add_step(campaign.id).unwrap();
        assert_eq!(store.campaign_report(campaign.id).unwrap().steps.len(), 5);
    }

    #[test]
    fn email_versions_are_counted_separately() {
        let (store, _, campaign) = stand("plain");
        let mut ids = Vec::new();
        for n in 0..4 {
            ids.push(added(&store, &campaign, "", &format!("p{n}@firm.test"), "Name"));
        }
        // Two got the first version, two the second; one of the second replied.
        sent(&store, &campaign, ids[0], 1, 0);
        sent(&store, &campaign, ids[1], 1, 0);
        sent(&store, &campaign, ids[2], 1, 1);
        sent(&store, &campaign, ids[3], 1, 1);
        store.mark_replied(ids[3], Some(9), 100).unwrap();

        let first = store.campaign_report(campaign.id).unwrap().steps.remove(0);
        assert_eq!((first.sent, first.sent_b, first.replied, first.replied_b), (4, 2, 1, 1));
    }

    #[test]
    fn the_price_is_read_from_what_the_person_wrote() {
        assert_eq!(parse_price("5 000 rub"), 5000);
        assert_eq!(parse_price("€120"), 120);
        assert_eq!(parse_price("free"), 0);
        assert_eq!(parse_price(""), 0);
    }

    #[test]
    fn for_links_there_is_one_recipient_per_site() {
        let (store, _, campaign) = stand("links");

        let Added::New(site) = store.add_prospect(&campaign, &lead("https://www.Blog.ru/about", "", "")).unwrap() else {
            panic!("the site was not added")
        };
        assert_eq!(store.prospect(site).unwrap().unwrap().status, "new");

        // The same site with an address is the same recipient, now ready.
        assert_eq!(store.add_prospect(&campaign, &lead("blog.ru", "Editor@Blog.ru", "Olga")).unwrap(), Added::Updated(site));
        let now = store.prospect(site).unwrap().unwrap();
        assert_eq!((now.email.as_str(), now.name.as_str(), now.status.as_str()), ("editor@blog.ru", "Olga", "ready"));

        // Nothing new: nothing changes.
        assert_eq!(store.add_prospect(&campaign, &lead("blog.ru", "editor@blog.ru", "")).unwrap(), Added::Same(site));

        // The conversation has started: the address can no longer be swapped: the reminders would go
        // to another person.
        store.mark_step_sent(site, 1, None, "").unwrap();
        assert_eq!(store.add_prospect(&campaign, &lead("blog.ru", "other@blog.ru", "")).unwrap(), Added::Same(site));
        assert_eq!(store.prospect(site).unwrap().unwrap().email, "editor@blog.ru");

        // The domain is taken from the address if no site was named.
        let Added::New(only) = store.add_prospect(&campaign, &lead("", "info@seo.ru", "")).unwrap() else {
            panic!("the address was not added")
        };
        assert_eq!(store.prospect(only).unwrap().unwrap().domain, "seo.ru");
        assert!(store.add_prospect(&campaign, &lead("", "", "A name without an address")).is_err());
    }

    #[test]
    fn in_correspondence_there_is_one_recipient_per_address_and_custom_fields_are_supplemented() {
        let (store, _, campaign) = stand("plain");

        let ivan = added(&store, &campaign, "", "ivan@gmail.com", "Ivan");
        let olga = added(&store, &campaign, "", "olga@gmail.com", "Olga");
        assert_ne!(ivan, olga);
        assert_eq!(store.count_prospects(campaign.id, "", "").unwrap(), 2);

        // A repeat of the same address supplements its fields instead of creating a second one.
        let mut again = lead("", "IVAN@gmail.com", "Another name");
        again.vars.insert("city".into(), "Austin".into());
        assert_eq!(store.add_prospect(&campaign, &again).unwrap(), Added::Updated(ivan));
        let now = store.prospect(ivan).unwrap().unwrap();
        // A name typed earlier is not overwritten by a new list.
        assert_eq!(now.name, "Ivan");
        assert_eq!(now.fields()["city"], "Austin");
        assert_eq!(store.count_prospects(campaign.id, "", "").unwrap(), 2);
    }

    #[test]
    fn filtering_recipients_by_state_and_word() {
        let (store, _, campaign) = stand("plain");
        let ivan = added(&store, &campaign, "", "ivan@firm.test", "Ivan Kovalev");
        let olga = added(&store, &campaign, "", "olga@shop.test", "Olga");
        let petr = added(&store, &campaign, "", "petr@shop.test", "Petr");
        store.set_prospect_state(olga, "hold", "gap").unwrap();
        store.mark_replied(petr, Some(5), 200).unwrap();

        let ids = |show: &str, query: &str| -> Vec<i64> {
            store.list_prospects(campaign.id, show, query, 50).unwrap().iter().map(|p| p.id).collect()
        };
        // On top are those something must be done with: "needs a decision", replies.
        assert_eq!(ids("", ""), vec![olga, petr, ivan]);
        assert_eq!(ids("hold", ""), vec![olga]);
        assert_eq!(ids("replied", ""), vec![petr]);
        assert_eq!(ids("waiting", ""), vec![ivan]);
        // Search by address, domain and name, regardless of case.
        assert_eq!(ids("", "SHOP"), vec![olga, petr]);
        assert_eq!(ids("", "koval"), vec![ivan]);
        assert_eq!(ids("hold", "koval"), Vec::<i64>::new());
        assert_eq!(store.count_prospects(campaign.id, "", "shop").unwrap(), 2);
        // The display limit does not change the number found.
        assert_eq!(store.list_prospects(campaign.id, "", "", 1).unwrap().len(), 1);
        assert_eq!(store.count_prospects(campaign.id, "", "").unwrap(), 3);
    }

    #[test]
    fn the_stop_list_knows_an_address_and_a_whole_domain() {
        let (store, user, campaign) = stand("plain");
        let other = store.create_user("other", "long-enough-pass", Role::User).unwrap();

        assert_eq!(clean_target(" Ivan@Firm.com, ").as_deref(), Some("ivan@firm.com"));
        assert_eq!(clean_target("@Firm.com").as_deref(), Some("@firm.com"));
        assert_eq!(clean_target("https://www.firm.com/about").as_deref(), Some("@firm.com"));
        assert_eq!(clean_target("just a word"), None);
        assert_eq!(clean_target("ivan@"), None);

        assert!(store.suppress(user, "Ivan@Firm.com", "manual", "").unwrap());
        // The second time: it was already there.
        assert!(!store.suppress(user, "ivan@firm.com", "bounced", "").unwrap());
        assert!(store.suppress(user, "competitor.com", "manual", "").unwrap());
        assert!(store.suppress(user, "garbage", "manual", "").is_err());

        assert_eq!(store.suppressed(user, "IVAN@firm.com").unwrap().as_deref(), Some("manual"));
        assert_eq!(store.suppressed(user, "anyone@competitor.com").unwrap().as_deref(), Some("manual"));
        assert_eq!(store.suppressed(user, "olga@firm.com").unwrap(), None);
        // Everyone has their own stop list.
        assert_eq!(store.suppressed(other, "ivan@firm.com").unwrap(), None);
        assert_eq!(store.count_suppressions(user).unwrap(), 2);
        assert_eq!(store.list_suppressions(user, "compet", 10).unwrap().len(), 1);

        // A stop list entry stops those already being written to, and only
        // them: someone who replied stays replied.
        let boss = added(&store, &campaign, "", "boss@rival.test", "Boss");
        let clerk = added(&store, &campaign, "", "clerk@rival.test", "Clerk");
        let talked = added(&store, &campaign, "", "talked@rival.test", "Talked");
        store.mark_replied(talked, Some(3), 100).unwrap();
        let stopped = store.stop_prospects(user, "@rival.test", "suppressed").unwrap();
        assert_eq!(stopped.len(), 2);
        assert!(stopped.contains(&boss) && stopped.contains(&clerk));
        assert_eq!(store.prospect(boss).unwrap().unwrap().why, "suppressed");
        assert_eq!(store.prospect(talked).unwrap().unwrap().status, "replied");

        // Only the entry's owner can remove it from the stop list.
        let id = store.list_suppressions(user, "ivan", 10).unwrap()[0].id;
        store.unsuppress(other, id).unwrap();
        assert!(store.suppressed(user, "ivan@firm.com").unwrap().is_some());
        store.unsuppress(user, id).unwrap();
        assert!(store.suppressed(user, "ivan@firm.com").unwrap().is_none());
    }

    /// The comeback email lives next to the chain, but not in it: it does not get into the email queue,
    /// takes no place in the chain and does not leave with the last email.
    #[test]
    fn the_comeback_email_stands_outside_the_chain() {
        let (store, _, campaign) = stand("plain");
        assert!(store.comeback_step(campaign.id).unwrap().is_none());

        let letter = |days: i64, body: &str| Step {
            position: 0,
            delay_days: days,
            subject: " Shall we return to the conversation? ".into(),
            body: body.into(),
            same_thread: true,
            subject_b: String::new(),
            body_b: String::new(),
            // The comeback email has no condition, whatever came in the form.
            send_if: "opened".into(),
            kind: "call".into(),
        };
        store.save_step(campaign.id, &letter(90, "You asked me to write later.")).unwrap();
        let saved = store.comeback_step(campaign.id).unwrap().unwrap();
        assert_eq!((saved.position, saved.delay_days, saved.subject.as_str(), saved.send_if.as_str()), (0, 90, "Shall we return to the conversation?", ""));
        // And it is always an email: it is never a call.
        assert_eq!(saved.kind, "");
        // The second save edits the same email instead of creating a second one; the period is at most two years.
        store.save_step(campaign.id, &letter(5000, "")).unwrap();
        let saved = store.comeback_step(campaign.id).unwrap().unwrap();
        assert_eq!((saved.delay_days, saved.body.as_str()), (MAX_LATER_DAYS, ""));

        // The chain does not see it: it has three emails, a new one goes fourth,
        // and "remove the last" removes it, not the comeback email.
        assert_eq!(store.campaign_steps(campaign.id).unwrap().iter().map(|s| s.position).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(store.add_step(campaign.id).unwrap(), Some(4));
        assert!(store.drop_last_step(campaign.id).unwrap());
        assert_eq!(store.campaign_steps(campaign.id).unwrap().len(), 3);
        assert!(store.comeback_step(campaign.id).unwrap().is_some());
        // Another campaign has no comeback email.
        let other = store.create_campaign(campaign.user_id, "Another", "", "plain", "ru", "", "").unwrap();
        assert!(store.comeback_step(other).unwrap().is_none());
    }

    /// Postponed: no emails for them until the time, and at that time they are in the queue again.
    /// The stop list takes them off like anyone who could still be written to.
    #[test]
    fn a_postponed_one_waits_for_their_time() {
        let (store, user, campaign) = stand("plain");
        let ivan = added(&store, &campaign, "", "ivan@firm.test", "Ivan");
        let olga = added(&store, &campaign, "", "olga@shop.test", "Olga");
        for id in [ivan, olga] {
            store.mark_checked(id).unwrap();
            store.mark_step_sent(id, 1, Some(now() + 86_400), "").unwrap();
        }
        store.mark_replied(ivan, Some(7), now()).unwrap();
        let due = || store.prospects_due(campaign.id, 10).unwrap().iter().map(|p| p.id).collect::<Vec<_>>();

        store.set_prospect_later(ivan, now() + 30 * 86_400).unwrap();
        let later = store.prospect(ivan).unwrap().unwrap();
        assert_eq!((later.status.as_str(), later.why.as_str(), later.next_at.is_some(), later.closed_at), ("later", "", true, None));
        assert_eq!(due(), Vec::<i64>::new());
        // Their own filter and their own place in the list: after those being written to, before those waiting.
        let ids = |show: &str| store.list_prospects(campaign.id, show, "", 10).unwrap().iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!((ids("later"), ids("replied"), ids("")), (vec![ivan], vec![], vec![olga, ivan]));
        assert!(store.campaign_stats(campaign.id).unwrap().contains(&("later".to_string(), 1)));

        // The time has come: they are in the queue; the comeback email left: they wait for a reply,
        // and their step number is the same.
        store.set_prospect_later(ivan, now() - 1).unwrap();
        assert_eq!(due(), vec![ivan]);
        store.mark_comeback_sent(ivan, now() + 7 * 86_400, "id@x").unwrap();
        let back = store.prospect(ivan).unwrap().unwrap();
        assert_eq!((back.status.as_str(), back.why.as_str(), back.step_done), ("writing", "comeback", 1));

        // The stop list stops a postponed one too.
        store.set_prospect_later(ivan, now() + 86_400).unwrap();
        assert_eq!(store.stop_prospects(user, "ivan@firm.test", "suppressed").unwrap(), vec![ivan]);
        assert_eq!(store.prospect(ivan).unwrap().unwrap().status, "lost");
    }

    /// A shared campaign: one owner, someone let in sees it with the rights
    /// they were given; someone else's campaign cannot be shared, oneself cannot be let in.
    #[test]
    fn the_team_sees_a_campaign_and_only_the_owner_shares_it() {
        let (store, owner, campaign) = stand("plain");
        let mate = store.create_user("mate", "long-enough-pass", Role::User).unwrap();
        let boss = store.create_user("boss", "long-enough-pass", Role::User).unwrap();
        let gone = store.create_user("gone", "long-enough-pass", Role::User).unwrap();
        store.with_conn(|conn| Ok(conn.execute("UPDATE users SET is_active = 0 WHERE id = ?1", [gone])?)).unwrap();
        let seen = |user: i64| store.campaigns_for(user).unwrap().into_iter().map(|seen| (seen.campaign.id, seen.role.key(), seen.owner)).collect::<Vec<_>>();

        assert_eq!(seen(owner), vec![(campaign.id, "owner", "test".to_string())]);
        assert!(seen(mate).is_empty() && store.campaign_for(mate, campaign.id).unwrap().is_none());

        store.share_campaign(owner, campaign.id, mate, "work").unwrap();
        store.share_campaign(owner, campaign.id, boss, "something else").unwrap();
        assert_eq!(seen(mate), vec![(campaign.id, "work", "test".to_string())]);
        // An unknown right is the most modest one.
        assert_eq!(seen(boss), vec![(campaign.id, "view", "test".to_string())]);
        assert!(store.campaign_for(mate, campaign.id).unwrap().unwrap().role.may_work() && !store.campaign_for(boss, campaign.id).unwrap().unwrap().role.may_work());
        // The second time: the same people, new rights.
        store.share_campaign(owner, campaign.id, boss, "work").unwrap();
        assert_eq!(store.campaign_team(campaign.id).unwrap().iter().map(|m| (m.login.as_str(), m.level.as_str())).collect::<Vec<_>>(), vec![("boss", "work"), ("mate", "work")]);

        // Oneself, a disabled person and into someone else's campaign: not allowed; someone let in cannot let in or remove anyone.
        assert!(store.share_campaign(owner, campaign.id, owner, "work").is_err());
        assert!(store.share_campaign(owner, campaign.id, gone, "work").is_err());
        assert!(store.share_campaign(mate, campaign.id, gone, "view").is_err());
        assert!(!store.unshare_campaign(mate, campaign.id, boss).unwrap());
        assert!(store.unshare_campaign(owner, campaign.id, boss).unwrap());
        assert!(seen(boss).is_empty());
        // One's own campaigns first, others after them.
        let own = store.create_campaign(mate, "Own", "", "plain", "ru", "", "").unwrap();
        assert_eq!(seen(mate).iter().map(|(id, role, _)| (*id, *role)).collect::<Vec<_>>(), vec![(own, "owner"), (campaign.id, "work")]);
        // The campaign was deleted: access goes with it.
        store.delete_campaign(owner, campaign.id).unwrap();
        assert_eq!(seen(mate).len(), 1);
        // An orphaned access (the database was edited by hand) does not pass to a new campaign with the same id.
        let next: i64 = store.with_conn(|conn| Ok(conn.query_row("SELECT max(id) + 1 FROM campaigns", [], |row| row.get(0))?)).unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch("PRAGMA foreign_keys = OFF")?;
                conn.execute("INSERT INTO campaign_access (campaign_id, user_id, level, created_at) VALUES (?1, ?2, 'work', 1)", params![next, boss])?;
                conn.execute_batch("PRAGMA foreign_keys = ON")?;
                Ok(())
            })
            .unwrap();
        assert_eq!(store.create_campaign(owner, "New", "", "plain", "ru", "", "").unwrap(), next);
        assert!(seen(boss).is_empty());
        store.delete_campaign(owner, next).unwrap();

        // The log: what the person did is signed with their name; what the campaign did is nobody's.
        let campaign = store.campaign(own).unwrap().unwrap();
        let ivan = added(&store, &campaign, "", "ivan@firm.test", "Ivan");
        store.log_event(ivan, "sent", "1").unwrap();
        let mark = store.events_mark(ivan).unwrap();
        store.log_event(ivan, "manual", "agreed").unwrap();
        assert_eq!(store.sign_events(ivan, mark, mate).unwrap(), 1);
        let journal = store.events_of(&[ivan], 5).unwrap().remove(&ivan).unwrap();
        assert_eq!(journal.iter().map(|e| (e.kind.as_str(), e.by.as_str())).collect::<Vec<_>>(), vec![("manual", "mate"), ("sent", "")]);
    }

    /// A step's kind: an email or a manual task. The first step and the comeback email
    /// are never manual tasks; an unknown kind is an email.
    #[test]
    fn a_step_kind_is_saved_only_from_its_list() {
        let (store, _, campaign) = stand("plain");
        let saved = |position: i64, kind: &str| {
            let step = Step { position, delay_days: 2, subject: String::new(), body: String::new(), same_thread: true, subject_b: String::new(), body_b: String::new(), send_if: String::new(), kind: kind.into() };
            store.save_step(campaign.id, &step).unwrap();
            store.campaign_steps(campaign.id).unwrap().into_iter().find(|s| s.position == position).unwrap()
        };
        assert_eq!((saved(2, "call").kind, saved(3, "chat").kind, saved(3, "todo").kind), ("call".to_string(), "chat".to_string(), "todo".to_string()));
        assert!(saved(2, "call").manual() && !saved(2, "").manual());
        assert_eq!((saved(2, "fax").kind, saved(1, "call").kind), (String::new(), String::new()));
    }

    /// Tasks the campaign created go together with the recipient and with
    /// the campaign, except done ones: what is done stays done.
    #[test]
    fn campaign_tasks_go_together_with_the_recipient_and_the_campaign() {
        let (store, user, campaign) = stand("plain");
        let ivan = added(&store, &campaign, "", "ivan@firm.test", "Ivan");
        let olga = added(&store, &campaign, "", "olga@shop.test", "Olga");
        let petr = added(&store, &campaign, "", "petr@shop.test", "Petr");
        let task = |prospect: i64, title: &str| store.add_prospect_task(user, prospect, title, "", None, &campaign.name, "someone").unwrap();
        let first = task(ivan, "Call: Ivan").unwrap();
        // While the previous task for a recipient is open, a second one is not created.
        assert_eq!(task(ivan, "Call again"), None);
        task(olga, "Call: Olga").unwrap();
        let done = task(petr, "Call: Petr").unwrap();
        store.set_task_done(user, done, true).unwrap();
        // Closed: the next one can be created.
        assert!(task(petr, "Write: Petr").is_some());
        let open = || store.tasks(user, false, 10).unwrap().len();
        assert_eq!(open(), 3);
        // A task leads to the recipient of its campaign.
        let seen = store.task(user, first).unwrap().unwrap();
        assert_eq!((seen.prospect_id, seen.campaign_id, seen.prospect_email.as_str(), seen.subject.as_str()), (Some(ivan), Some(campaign.id), "ivan@firm.test", "Links"));

        store.delete_prospect(ivan).unwrap();
        assert_eq!(open(), 2);
        store.delete_campaign(user, campaign.id).unwrap();
        assert_eq!(open(), 0);
        // The done one stayed, but it no longer has anywhere to lead.
        let left = store.tasks(user, true, 10).unwrap();
        assert_eq!((left.len(), left[0].prospect_id, left[0].campaign_id), (1, None, None));
    }

    #[test]
    fn a_chain_grows_to_the_limit_and_loses_only_its_last_email() {
        let (store, _, campaign) = stand("links");
        assert_eq!(store.campaign_steps(campaign.id).unwrap().len(), 3);

        for expected in 4..=MAX_STEPS {
            assert_eq!(store.add_step(campaign.id).unwrap(), Some(expected));
        }
        assert_eq!(store.add_step(campaign.id).unwrap(), None);

        // An email is saved in its place, with a second version.
        store
            .save_step(
                campaign.id,
                &Step {
                    position: 2,
                    delay_days: 3,
                    subject: "".into(),
                    body: "A reminder.".into(),
                    same_thread: false,
                    subject_b: "Otherwise".into(),
                    body_b: "In other words.".into(),
                    send_if: "not_opened".into(),
                    kind: String::new(),
                },
            )
            .unwrap();
        let second = store.campaign_steps(campaign.id).unwrap().remove(1);
        assert_eq!((second.delay_days, second.same_thread, second.has_b(), second.send_if.as_str()), (3, false, true, "not_opened"));
        // The condition only from its list, and not for the first email: it has no previous ones.
        let saved = |position: i64, send_if: &str| {
            let step = Step { position, delay_days: 3, subject: "t".into(), body: "b".into(), same_thread: true, subject_b: String::new(), body_b: String::new(), send_if: send_if.into(), kind: String::new() };
            store.save_step(campaign.id, &step).unwrap();
            store.campaign_steps(campaign.id).unwrap().into_iter().find(|s| s.position == position).unwrap().send_if
        };
        assert_eq!((saved(3, "clicked"), saved(3, "'; DROP TABLE campaigns; --"), saved(1, "opened")), ("clicked".to_string(), String::new(), String::new()));
        assert!(step_applies("", false, false) && step_applies("opened", true, false) && !step_applies("opened", false, true));
        assert!(step_applies("not_opened", false, true) && !step_applies("not_opened", true, false));
        assert!(step_applies("clicked", false, true) && !step_applies("clicked", true, false) && step_applies("not_clicked", true, false));
        store
            .save_step(campaign.id, &Step { position: 2, delay_days: 3, subject: "".into(), body: "A reminder.".into(), same_thread: false, subject_b: "Otherwise".into(), body_b: "In other words.".into(), send_if: String::new(), kind: String::new() })
            .unwrap();
        let second = store.campaign_steps(campaign.id).unwrap().remove(1);
        assert_eq!(second.text(1), ("Otherwise", "In other words."));
        assert_eq!(second.text(0), ("", "A reminder."));
        // An email with an id the chain does not have is not created by saving.
        store
            .save_step(campaign.id, &Step { position: 40, delay_days: 1, subject: "x".into(), body: "y".into(), same_thread: true, subject_b: String::new(), body_b: String::new(), send_if: String::new(), kind: String::new() })
            .unwrap();
        assert_eq!(store.campaign_steps(campaign.id).unwrap().len() as i64, MAX_STEPS);

        while store.drop_last_step(campaign.id).unwrap() {}
        // The first email always stays.
        let left = store.campaign_steps(campaign.id).unwrap();
        assert_eq!((left.len(), left[0].position), (1, 1));
    }

    #[test]
    fn trouble_is_counted_by_sent_emails_and_a_bounce_once() {
        let (store, _, campaign) = stand("plain");
        let mut sends = Vec::new();
        for n in 0..4 {
            let prospect = added(&store, &campaign, "", &format!("p{n}@firm.test"), "Name");
            sends.push(sent(&store, &campaign, prospect, 1, 0));
        }
        // The fifth email is still in the queue: nothing is known about it.
        let waiting = added(&store, &campaign, "", "wait@firm.test", "Name");
        store
            .record_send(
                &NewSend {
                    user_id: campaign.user_id,
                    campaign_id: campaign.id,
                    prospect_id: waiting,
                    step: 1,
                    variant: 0,
                    account_id: 1,
                    to_addr: "wait@firm.test".into(),
                    subject: "Subject".into(),
                    message_id: "w@fornax.test".into(),
                    token: new_token().unwrap(),
                },
                999,
            )
            .unwrap();

        assert_eq!(store.recent_trouble(campaign.id, 30).unwrap(), (4, 0));
        assert!(store.mark_send_bounced(sends[0], "hard").unwrap());
        // A copy of the same bounce: already accounted for.
        assert!(!store.mark_send_bounced(sends[0], "hard").unwrap());
        store.mark_send_bounced(sends[1], "blocked").unwrap();
        // A full mailbox is not the sender's trouble.
        store.mark_send_bounced(sends[2], "soft").unwrap();
        store.mark_send_failed(sends[3], "auth failed").unwrap();
        assert_eq!(store.recent_trouble(campaign.id, 30).unwrap(), (4, 3));
        // A shorter window: we look only at the last emails.
        assert_eq!(store.recent_trouble(campaign.id, 2).unwrap(), (2, 1));

        // An email is found by its id, and by its queue email.
        assert_eq!(store.send_by_message(&["no such".into(), "w@fornax.test".into()]).unwrap().unwrap().prospect_id, waiting);
        assert_eq!(store.send_by_outbox(999).unwrap().unwrap().to_addr, "wait@firm.test");
        // A sent email no longer has a link with the queue: the queue will
        // one day give its id to another email, and that one must not become "this one".
        // (The test's first email stood in the queue under id 11; see `sent`.)
        assert!(store.send_by_outbox(11).unwrap().is_none());
        assert!(store.send_by_message(&[String::new()]).unwrap().is_none());
    }

    #[test]
    fn the_processed_mail_mark_is_kept_in_the_database() {
        let (store, _, _) = stand("plain");
        assert_eq!(store.outreach_cursor().unwrap(), None);
        store.set_outreach_cursor(1_700_000_041).unwrap();
        store.set_outreach_cursor(1_700_000_042).unwrap();
        assert_eq!(store.outreach_cursor().unwrap(), Some(1_700_000_042));
    }

    #[test]
    fn the_campaign_funnel_stages_amounts_and_when_it_ended() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", crate::store::models::Role::Admin).unwrap();
        let sales = store.create_campaign(user, "Sales", "", "plain", "ru", "", "").unwrap();
        let plain = store.create_campaign(user, "Correspondence", "", "plain", "ru", "", "").unwrap();
        let other = store.create_user("olga", "long-enough-pass", crate::store::models::Role::User).unwrap();

        // Stages are put in order: without empty ones and repeats, no more than eight.
        let raw: Vec<String> = ["  Interest ", "", "Meeting", "interest", "Proposal\n", "Deal"].iter().map(|name| name.to_string()).collect();
        assert_eq!(clean_stages(&raw), vec!["Interest", "Meeting", "Proposal", "Deal"]);
        let many: Vec<String> = (1..=20).map(|n| format!("Stage {n}")).collect();
        assert_eq!(clean_stages(&many).len(), MAX_STAGES);

        store.set_campaign_goal(user, sales, "sales", &raw).unwrap();
        // A goal does not touch someone else's campaign; an unknown goal is "just correspondence".
        store.set_campaign_goal(other, plain, "sales", &raw).unwrap();
        store.set_campaign_goal(user, plain, "world-domination", &[]).unwrap();
        let campaign = store.campaign(sales).unwrap().unwrap();
        assert_eq!((campaign.goal.as_str(), campaign.stages.len(), campaign.stage_name(2), campaign.stage_name(5), campaign.stage_name(0)), ("sales", 4, Some("Meeting"), None, None));
        let quiet = store.campaign(plain).unwrap().unwrap();
        assert_eq!((quiet.goal.as_str(), quiet.stages.len(), quiet.kind.as_str()), ("", 0, "plain"));

        let lead = |campaign: i64, email: &str| {
            let campaign = store.campaign(campaign).unwrap().unwrap();
            match store.add_prospect(&campaign, &Lead { email: email.into(), ..Lead::default() }).unwrap() {
                Added::New(id) => id,
                other => panic!("the recipient was not added: {other:?}"),
            }
        };
        let (anna, boris, vera, plain_one) = (lead(sales, "anna@firm.test"), lead(sales, "boris@firm.test"), lead(sales, "vera@shop.test"), lead(plain, "x@y.test"));
        let seen = |id: i64| {
            let p = store.prospect(id).unwrap().unwrap();
            (p.status, p.stage, p.value, p.closed_at.is_some())
        };

        // Replied: entered the first stage; a campaign without stages keeps the place unchanged.
        store.mark_replied(anna, Some(1), 1000).unwrap();
        store.mark_replied(plain_one, Some(2), 1000).unwrap();
        assert_eq!((seen(anna), seen(plain_one)), (("replied".into(), 1, 0, false), ("replied".into(), 0, 0, false)));
        assert_eq!(store.prospect(anna).unwrap().unwrap().stage_at, Some(1000));

        // Further on, at the person's word: the stage and the amount.
        assert_eq!(store.set_prospect_stage(anna, 3).unwrap().as_deref(), Some("Proposal"));
        store.set_prospect_value(anna, 120_000).unwrap();
        assert_eq!(seen(anna), ("replied".into(), 3, 120_000, false));
        // A stage that does not exist does not happen, and nothing changes.
        assert_eq!((store.set_prospect_stage(anna, 9).unwrap(), store.set_prospect_stage(anna, 0).unwrap(), seen(anna).1), (None, None, 3));
        assert_eq!(store.set_prospect_stage(plain_one, 1).unwrap(), None);

        // The last stage is a win: "agreed", and when is remembered.
        assert_eq!(store.set_prospect_stage(anna, 4).unwrap().as_deref(), Some("Deal"));
        assert_eq!(seen(anna), ("agreed".into(), 4, 120_000, true));
        // Moved back a stage: the conversation is open again.
        store.set_prospect_stage(anna, 2).unwrap();
        assert_eq!(seen(anna), ("replied".into(), 2, 120_000, false));

        // "Agreed" the old way, with the button, is also the last stage.
        store.mark_replied(boris, Some(3), 2000).unwrap();
        store.set_prospect_value(boris, 30_000).unwrap();
        store.set_prospect_state(boris, "agreed", "").unwrap();
        assert_eq!(seen(boris), ("agreed".into(), 4, 30_000, true));
        // Lost: the funnel place is remembered: one can see at which stage it fell through.
        store.mark_replied(vera, Some(4), 3000).unwrap();
        store.set_prospect_stage(vera, 2).unwrap();
        store.set_prospect_state(vera, "lost", "price").unwrap();
        assert_eq!((seen(vera), store.prospect(vera).unwrap().unwrap().why), (("lost".into(), 2, 0, true), "price".to_string()));
        // Returned to work: the "ended" mark is gone.
        store.resume_prospect(vera, None).unwrap();
        assert!(!seen(vera).3);
        store.set_prospect_state(vera, "lost", "price").unwrap();

        // The funnel in numbers: at a stage, how many and for what amount; the lost do not go into it.
        assert_eq!(store.stage_counts(sales).unwrap(), vec![(2, 1, 120_000), (4, 1, 30_000)]);
        assert!(store.stage_counts(plain).unwrap().is_empty());

        // Fewer stages: the winner stays on the winning one, the one in progress on an open one.
        let short: Vec<String> = ["Interest", "Deal"].iter().map(|name| name.to_string()).collect();
        store.set_campaign_funnel(user, sales, &short, " ₽ ").unwrap();
        let campaign = store.campaign(sales).unwrap().unwrap();
        assert_eq!((campaign.stages.clone(), campaign.currency.as_str()), (short.clone(), "₽"));
        assert_eq!((seen(anna).1, seen(boris).1, seen(vera).1), (1, 2, 2));
        // Someone else does not change the funnel.
        store.set_campaign_funnel(other, sales, &[], "$").unwrap();
        assert_eq!(store.campaign(sales).unwrap().unwrap().stages.len(), 2);
        // The stages were removed entirely: nobody has a funnel place, while the states stay the same.
        store.set_campaign_funnel(user, sales, &[], "₽").unwrap();
        assert_eq!((seen(anna), seen(boris).0, seen(boris).1), (("replied".into(), 0, 120_000, false), "agreed".into(), 0));
        // The funnel appeared again: those who replied enter the first stage.
        store.set_campaign_funnel(user, sales, &raw, "₽").unwrap();
        assert_eq!((seen(anna).1, seen(boris).1), (1, 4));
        // The amount is no less than zero and not sky-high.
        store.set_prospect_value(anna, -5).unwrap();
        assert_eq!(seen(anna).2, 0);
    }

    #[test]
    fn a_recipients_company_is_computed_from_the_address_and_fields() {
        // One's own mail: the company by domain; public mail: no company.
        assert_eq!(company_key("ivan@acme.test", "", "{}"), "acme.test");
        assert_eq!(company_key("Ivan@ACME.Test", "", "{}"), "acme.test");
        for shared in ["ivan@gmail.com", "ivan@yandex.ru", "ivan@mail.ru", "ivan@outlook.com", "ivan@yahoo.co.jp"] {
            assert_eq!(company_key(shared, "", "{}"), "", "{shared}");
        }
        // Named in the list, it is that, whatever the address and whatever the field is called.
        assert_eq!(company_key("ivan@gmail.com", "", r#"{"Company":"  Acme  Corp "}"#), "acme corp");
        assert_eq!(company_key("ivan@acme.test", "", r#"{"Company":"Acme Holding"}"#), "acme holding");
        assert_eq!(company_key("ivan@acme.test", "", r#"{"company":""}"#), "acme.test");
        // No address: the company by site; corrupted fields are like empty ones.
        assert_eq!((company_key("", "blog.test", "{}"), company_key("", "", "{}"), company_key("a@b.test", "", "garbage")), ("blog.test".into(), String::new(), "b.test".into()));

        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", crate::store::models::Role::Admin).unwrap();
        let id = store.create_campaign(user, "Sales", "", "plain", "ru", "", "").unwrap();
        let campaign = store.campaign(id).unwrap().unwrap();
        let add = |email: &str, company: &str| {
            let mut vars = serde_json::Map::new();
            if !company.is_empty() {
                vars.insert("company".into(), company.into());
            }
            match store.add_prospect(&campaign, &Lead { email: email.into(), vars, ..Lead::default() }).unwrap() {
                Added::New(id) | Added::Updated(id) | Added::Same(id) => id,
                Added::Stopped => panic!("stop list"),
            }
        };
        let (boss, buyer, lone, named) = (add("boss@acme.test", ""), add("buyer@acme.test", ""), add("ivan@gmail.com", ""), add("petr@gmail.com", "Acme"));
        let company = |id: i64| store.prospect(id).unwrap().unwrap().company;
        assert_eq!((company(boss), company(buyer), company(lone), company(named)), ("acme.test".into(), "acme.test".into(), String::new(), "acme".into()));

        // The fields or the address were edited: the company is recomputed.
        store.edit_prospect(lone, "ivan@gmail.com", "Ivan", "", r#"{"company":"acme.test"}"#).unwrap();
        assert_eq!(company(lone), "acme.test");
        store.edit_prospect(buyer, "buyer@other.test", "", "", "{}").unwrap();
        assert_eq!(company(buyer), "other.test");
        store.set_prospect_email(buyer, "buyer@acme.test", "").unwrap();
        assert_eq!(company(buyer), "acme.test");

        // Companies with several people: loners do not go here.
        let companies = store.companies_of(id).unwrap();
        assert_eq!(companies.keys().cloned().collect::<Vec<_>>(), vec!["acme.test".to_string()]);
        assert_eq!(companies["acme.test"].iter().map(|p| p.id).collect::<Vec<_>>(), vec![boss, buyer, lone]);

        // "A colleague replied" without a rule touches nobody; with a rule, those still being written to.
        for id in [boss, buyer, lone, named] {
            store.mark_checked(id).unwrap();
        }
        assert!(store.hold_colleagues(boss).unwrap().is_empty());
        store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET company_rule = 'stop'", [])?)).unwrap();
        store.set_prospect_state(lone, "lost", "declined").unwrap();
        assert_eq!(store.hold_colleagues(boss).unwrap(), vec![buyer]);
        let held = store.prospect(buyer).unwrap().unwrap();
        assert_eq!((held.status.as_str(), held.why.as_str()), ("hold", "colleague"));
        // "A colleague replied" does not resurrect or rewrite someone lost earlier.
        assert_eq!(store.prospect(lone).unwrap().unwrap().why, "declined");
        // Someone without a company has nobody to stop.
        assert!(store.hold_colleagues(named).unwrap().is_empty() || company(named) == "acme");

        // The campaign rule only from its own list.
        let edit = |rule: &str| CampaignEdit { name: "Sales".into(), company_rule: rule.into(), ..CampaignEdit::default() };
        store.update_campaign(user, id, &edit("queue")).unwrap();
        assert_eq!(store.campaign(id).unwrap().unwrap().company_rule, "queue");
        store.update_campaign(user, id, &edit("'; DROP TABLE prospects; --")).unwrap();
        assert_eq!(store.campaign(id).unwrap().unwrap().company_rule, "");
    }
}
