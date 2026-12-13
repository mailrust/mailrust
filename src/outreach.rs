// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Outreach: the campaign engine.
//!
//! There are four separate jobs here, and they must not be mixed up:
//!
//! - put the email together: fill in variables and expand phrase variants;
//! - decide whom to write to and when: limits, hours, pauses, mailbox rotation;
//! - understand what came back: a reply, an auto-reply, a bounce, a request not
//!   to write;
//! - do no harm: check the address before the email, respect the stop list and
//!   stop on our own when emails bounce.
//!
//! All of this runs on top of ordinary mail: emails go through the same
//! queue as those written by hand, replies arrive in the same mailbox. It is
//! not a side service but work with the same correspondence.

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use chrono_tz::Tz;

use crate::bounce::{self, Fate};
use crate::crypto::MasterKey;
use crate::store::Store;
use crate::store::outreach::{Campaign, Incoming, NewSend, Prospect, Send, Step};
use crate::store::users::Account;
use crate::verify::{self, Verdict};

/// How many recipients we look through per pass in search of someone we can
/// write to right now. One email goes out in the process: the campaign's pace is set
/// by its pause, not by the batch size.
const LOOK: i64 = 200;

/// How many addresses we check per pass.
const CHECKS: i64 = 15;

/// How many times per pass we call the assistant, for opening lines and for sorting
/// replies. It thinks for seconds, and a pass has to fit in a minute.
const ASKS: i64 = 3;

/// How long we postpone the next email to someone who sent an auto-reply.
/// The person is away, so they will not read a reminder a day later.
const AWAY_DAYS: i64 = 4;

/// How many days after the last email of the sequence we wait for a reply before
/// marking the recipient as "no reply".
const SILENCE_DAYS: i64 = 7;

/// How many recent emails we look at when deciding whether it is time to stop.
const TROUBLE_WINDOW: i64 = 30;

/// The address the client is visible at from outside: the unsubscribe link leads there.
/// The address is an installation setting (see `site`).
pub fn public_base() -> String {
    crate::site::base()
}

/// The unsubscribe link for the email with this token.
pub fn unsubscribe_url(token: &str) -> String {
    format!("{}/u/{token}", public_base())
}

/// The "pick a time" link for a campaign email: the booking page the
/// campaign named as its own, with the email's token, by which the booking recognises
/// the recipient. Empty means the campaign has no page or booking through it is closed.
pub fn meeting_url(campaign: &Campaign, token: &str) -> String {
    if campaign.booking_slug.is_empty() {
        return String::new();
    }
    format!("{}/meet/{}?p={token}", public_base(), campaign.booking_slug)
}

// ── Putting the email together ──────────────────────────────────────────

/// What fills in the email's variables.
pub struct Fill<'a> {
    pub prospect: &'a Prospect,
    pub campaign: &'a Campaign,
    /// The unsubscribe link of this particular email. Empty means the email goes without it.
    pub unsubscribe: &'a str,
    /// The "pick a time" link of this email; see `meeting_url`. Empty means
    /// the campaign has no booking page.
    pub meeting: &'a str,
}

/// The assembled email.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Letter {
    pub subject: String,
    pub body: String,
    /// Variables for which the recipient has nothing. With these the email does not
    /// go out: "Hello, !" is worse than an email a day later.
    pub missing: Vec<String>,
    /// Which variant of the email was chosen: 0 is the first, 1 the second.
    pub variant: i64,
}

/// The value of a variable.
enum Value {
    /// A regular one: empty means data is missing.
    Hard(String),
    /// An optional one: empty is simply skipped.
    Soft(String),
}

/// A recipient's own fields are parsed once per email, not for every
/// variable: `fields` are already parsed.
fn value_of(name: &str, fill: &Fill<'_>, fields: &serde_json::Map<String, serde_json::Value>) -> Value {
    let lower = name.to_lowercase();
    match lower.as_str() {
        "домен" | "сайт" | "domain" | "site" => Value::Hard(fill.prospect.domain.clone()),
        "имя" | "name" => Value::Hard(fill.prospect.name.trim().to_string()),
        "первое_имя" | "first_name" | "firstname" => Value::Hard(
            fill.prospect.name.split_whitespace().next().unwrap_or_default().to_string(),
        ),
        "адрес" | "email" => Value::Hard(fill.prospect.email.clone()),
        "ссылка" | "target" | "link" => Value::Hard(fill.campaign.target_url.clone()),
        "отписка" | "unsubscribe" => Value::Soft(fill.unsubscribe.to_string()),
        // A link to the booking page. Required: an email saying "pick a time
        // here:" without the link itself is worse than an email a day later.
        "встреча" | "запись" | "meeting" | "booking" => Value::Hard(fill.meeting.to_string()),
        "заход" | "opener" => Value::Soft(fill.prospect.opener.trim().to_string()),
        _ => {
            // The recipient's own field. Column names in a spreadsheet are written however,
            // so case does not matter.
            let found = fields
                .iter()
                .find(|(key, _)| key.to_lowercase() == lower)
                .map(|(_, value)| match value {
                    serde_json::Value::String(text) => text.trim().to_string(),
                    serde_json::Value::Null => String::new(),
                    other => other.to_string(),
                });
            Value::Hard(found.unwrap_or_default())
        }
    }
}

/// Fills in variables and expands phrase variants.
///
/// Variables are written as `{{domain}}`, with a fallback word as `{{name|there}}`;
/// variants as `{hi|hello}`. Variants are not there for looks:
/// ten thousand identical emails are the very sign by which spam filters
/// recognise bulk mail. Different words in the same email make it
/// look alive.
///
/// Variants first, then variables, and in exactly this order: a variable's
/// value comes from someone else's file, and braces in it must not
/// control the email.
pub fn render(template: &str, fill: &Fill<'_>, missing: &mut Vec<String>) -> String {
    render_with(template, fill, &fill.prospect.fields(), missing)
}

/// Template variables without a fallback word, as written,
/// without repeats: exactly those `render` would name as missing for a
/// recipient with no values at all. By this list the pre-launch check
/// learns who will lack data, without assembling an email for everyone.
///
/// Only for a template without phrase variants. With variants each recipient has
/// their own text, and which variables get into it only the substitution knows:
/// then `None`, and it has to do the counting.
pub fn hard_names(template: &str) -> Option<Vec<String>> {
    if has_variants(template) {
        return None;
    }
    let mut names: Vec<String> = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let tail = &rest[start + 2..];
        // An unclosed variable goes out as written, and so does everything after it.
        let Some(end) = tail.find("}}") else { break };
        let inside = &tail[..end];
        if !inside.contains('|') && !names.iter().any(|known| known == inside.trim()) {
            names.push(inside.trim().to_string());
        }
        rest = &tail[end + 2..];
    }
    Some(names)
}

/// Whether expanding variants can change the template: whether it has a single
/// brace. It walks the text with the same step as `expand_variants`; without such a
/// brace that one returns the template as is, whoever the recipient.
fn has_variants(template: &str) -> bool {
    let mut rest = template;
    loop {
        let Some(start) = rest.find('{') else { return false };
        let tail = &rest[start..];
        if !tail.starts_with("{{") {
            return true;
        }
        match tail.find("}}") {
            Some(end) => rest = &tail[end + 2..],
            None => return false,
        }
    }
}

/// Whether the recipient has a value for the variable, counted the same way as in
/// substitution. An optional variable always has one. `fields` are the recipient's
/// own fields, already parsed.
pub fn has_value(name: &str, fill: &Fill<'_>, fields: &serde_json::Map<String, serde_json::Value>) -> bool {
    match value_of(name, fill, fields) {
        Value::Soft(_) => true,
        Value::Hard(text) => !text.is_empty(),
    }
}

/// Substitution with the recipient's own fields parsed in advance: whoever
/// fills in several emails in a row has no reason to parse them for each one.
pub fn render_with(template: &str, fill: &Fill<'_>, fields: &serde_json::Map<String, serde_json::Value>, missing: &mut Vec<String>) -> String {
    let chosen = expand_variants(template, fill.prospect.id.unsigned_abs());

    let mut out = String::with_capacity(chosen.len() + 64);
    let mut rest = chosen.as_str();

    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];

        let Some(end) = tail.find("}}") else {
            out.push_str("{{");
            rest = tail;
            continue;
        };

        let inside = &tail[..end];
        let (name, fallback) = match inside.split_once('|') {
            Some((name, fallback)) => (name.trim(), Some(fallback.trim())),
            None => (inside.trim(), None),
        };

        let text = match value_of(name, fill, fields) {
            Value::Soft(text) => text,
            Value::Hard(text) if !text.is_empty() => text,
            Value::Hard(_) => match fallback {
                Some(word) => word.to_string(),
                None => {
                    if !missing.iter().any(|known| known == name) {
                        missing.push(name.to_string());
                    }
                    String::new()
                }
            },
        };

        out.push_str(&text);
        rest = &tail[end + 2..];
    }
    out.push_str(rest);

    tidy(&out)
}

/// Removes gaps in place of optional variables: a line of which
/// only an empty place is left must not leave a three-line hole in the email.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.replace("\r\n", "\n").split('\n') {
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
            out.push('\n');
        } else {
            blank = 0;
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    out.trim().to_string()
}

/// Expands `{one|two|three}`, choosing one variant.
///
/// The choice is not random but derived from the recipient's id: the same
/// email looks the same when assembled again. Randomness here
/// would mean that the email in the preview and the email in the mailbox are different
/// texts. Variables `{{…}}` inside variants stay as they are.
fn expand_variants(text: &str, seed: u64) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut counter = seed;

    loop {
        let Some(start) = rest.find('{') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];

        // A variable is not a choice: we copy it whole and move on.
        if tail.starts_with("{{") {
            match tail.find("}}") {
                Some(end) => {
                    out.push_str(&tail[..end + 2]);
                    rest = &tail[end + 2..];
                }
                None => {
                    out.push_str(tail);
                    break;
                }
            }
            continue;
        }

        match group_end(tail) {
            Some(end) => {
                let options = split_options(&tail[1..end]);
                if options.len() > 1 {
                    counter = counter.wrapping_mul(31).wrapping_add(17);
                    out.push_str(options[(counter as usize) % options.len()]);
                } else {
                    // Single braces in the text are left as they are.
                    out.push_str(&tail[..=end]);
                }
                rest = &tail[end + 1..];
            }
            None => {
                out.push('{');
                rest = &tail[1..];
            }
        }
    }

    out
}

/// Where a variant group started by the first brace of the line ends.
/// Variables inside are skipped; a nested group is not a group.
fn group_end(tail: &str) -> Option<usize> {
    let bytes = tail.as_bytes();
    let mut at = 1;
    while at < bytes.len() {
        match bytes[at] {
            b'{' if bytes.get(at + 1) == Some(&b'{') => {
                at += tail[at..].find("}}")? + 2;
            }
            b'{' => return None,
            b'}' => return Some(at),
            _ => at += 1,
        }
    }
    None
}

/// Splits a group into variants by the bar, except a bar inside a variable:
/// `{Hello, {{name|colleague}}|Good day}` is two variants, not three.
fn split_options(group: &str) -> Vec<&str> {
    let bytes = group.as_bytes();
    let mut out = Vec::new();
    let (mut from, mut at) = (0, 0);
    while at < bytes.len() {
        match bytes[at] {
            b'{' if bytes.get(at + 1) == Some(&b'{') => {
                at += group[at..].find("}}").map(|end| end + 2).unwrap_or(bytes.len() - at);
            }
            b'|' => {
                out.push(&group[from..at]);
                at += 1;
                from = at;
            }
            _ => at += 1,
        }
    }
    out.push(&group[from..]);
    out
}

/// The sequence as it will actually go: emails with text, in order, up to
/// the first empty one. A campaign is created with three emails, and not all
/// get filled: an empty reminder is not an email, and it must not go out. Without this
/// cut-off a recipient would get an email made of a signature and an unsubscribe line.
/// A step a person does is a different matter: "call" is a step even without
/// a single word of notes.
pub fn chain(steps: Vec<Step>) -> Vec<Step> {
    steps.into_iter().take_while(|step| step.manual() || !step.body.trim().is_empty()).collect()
}

/// Whether the template mentions an opening line from the assistant.
pub fn uses_opener(step: &Step) -> bool {
    [&step.subject, &step.body, &step.subject_b, &step.body_b].iter().any(|text| {
        let lower = text.to_lowercase();
        lower.contains("{{заход") || lower.contains("{{opener") || lower.contains("{{ заход") || lower.contains("{{ opener")
    })
}

/// Whether the step mentions the booking link: `{{meeting}}` and its names.
pub fn uses_meeting(step: &Step) -> bool {
    [&step.subject, &step.body, &step.subject_b, &step.body_b].iter().any(|text| {
        let lower: String = text.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
        ["{{встреча", "{{запись", "{{meeting", "{{booking"].iter().any(|name| lower.contains(name))
    })
}

/// Assembles the step's email for the recipient, exactly as it will go out.
///
/// `signature` is the signature of the mailbox the email will leave from; `first_subject` is
/// the subject of the first email as it actually went out: a reminder without its own
/// subject continues it.
pub fn compose(
    campaign: &Campaign,
    steps: &[Step],
    step: &Step,
    prospect: &Prospect,
    signature: &str,
    unsubscribe: &str,
    meeting: &str,
    first_subject: Option<&str>,
) -> Letter {
    let fill = Fill { prospect, campaign, unsubscribe, meeting };
    let mut missing = Vec::new();

    let variant = if step.has_b() { prospect.variant() } else { 0 };
    let (subject_text, body_text) = step.text(variant);

    let mut subject = render(subject_text, &fill, &mut missing)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    // A reminder in the same thread without its own subject is a reply to the first one.
    // So is the come-back email (number zero).
    if subject.is_empty() && step.position != 1 && step.same_thread {
        let first = match first_subject {
            Some(sent) if !sent.trim().is_empty() => sent.trim().to_string(),
            _ => steps
                .iter()
                .find(|s| s.position == 1)
                .map(|first| {
                    let first_variant = if first.has_b() { prospect.variant() } else { 0 };
                    render(first.text(first_variant).0, &fill, &mut Vec::new())
                })
                .unwrap_or_default(),
        };
        if !first.is_empty() {
            let already = first.get(..3).is_some_and(|start| start.eq_ignore_ascii_case("re:"));
            subject = if already { first } else { format!("Re: {first}") };
        }
    }

    let mut body = render(body_text, &fill, &mut missing);

    if campaign.signature && !signature.trim().is_empty() {
        body.push_str("\n\n-- \n");
        body.push_str(signature.trim());
    }

    let footer = render(&campaign.footer, &fill, &mut missing);
    if !footer.is_empty() {
        body.push_str("\n\n");
        body.push_str(&footer);
    }

    Letter { subject, body, missing, variant }
}

// ── When and from which mailbox ─────────────────────────────────────────

/// The time zone by which sending hours are counted: the recipient's own (the
/// `timezone` column in their fields), otherwise the campaign's zone. `None` means the server's zone.
pub fn zone_of(campaign: &Campaign, prospect: &Prospect) -> Option<Tz> {
    own_zone(campaign, prospect).map(|(zone, _)| zone).or_else(|| crate::when::parse_zone(&campaign.timezone))
}

/// The recipient's own zone, and where it is known from. One named in the list is
/// always trusted; it is guessed by city, country, phone and domain only when
/// the campaign asks for it. `None` means the recipient has no zone of their own.
pub fn own_zone(campaign: &Campaign, prospect: &Prospect) -> Option<(Tz, crate::zones::Source)> {
    let fields = prospect.fields();
    if let Some(zone) = crate::zones::named(&fields) {
        return Some((zone, crate::zones::Source::Named));
    }
    if !campaign.local_time {
        return None;
    }
    crate::zones::guess(&fields, &prospect.email, &prospect.domain)
}

/// Whether we can write right now, by the campaign's hours and days.
///
/// An email arriving at three in the morning on a Saturday reads as machine-sent bulk mail,
/// because that is what it is. The hours are the recipient's: "nine to six" in
/// Moscow and in New York are different seven hours of the day.
pub fn time_allows(campaign: &Campaign, zone: Option<Tz>, now: DateTime<Utc>) -> bool {
    let (weekday, hour) = match zone {
        Some(zone) => {
            let local = now.with_timezone(&zone);
            (local.weekday().number_from_monday(), local.hour() as i64)
        }
        None => {
            let local = now.with_timezone(&chrono::Local);
            (local.weekday().number_from_monday(), local.hour() as i64)
        }
    };

    if campaign.skip_weekend && weekday > 5 {
        return false;
    }
    hour >= campaign.send_from_hour && hour < campaign.send_to_hour
}

/// How many campaign emails can go out today.
///
/// With ramp-up the limit grows day by day: a domain that sent nothing
/// yesterday and two hundred emails today looks hacked.
pub fn allowance(campaign: &Campaign, now: i64) -> i64 {
    if campaign.ramp <= 0 {
        return campaign.daily_limit;
    }
    let days = campaign.started_at.map(|at| (now - at).max(0) / 86400).unwrap_or(0);
    (campaign.ramp * (days + 1)).min(campaign.daily_limit)
}

/// Which mailbox to write to the recipient from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// From this one.
    Box(i64),
    /// Their mailbox has used up its daily limit: this recipient is not to be
    /// written to today, the rest can be.
    Busy,
    /// All the campaign's mailboxes have used up their limit: that is all for today.
    Nobody,
}

/// A newsletter subscriber did something: the sequences that start on it take them in.
///
/// Called when a subscriber becomes subscribed or is edited (`clicked` is `None`), and
/// when they click a link in an issue (`clicked` is its address). Only a subscribed
/// person is taken, and only into a sequence of the list's owner. Going in twice is
/// harmless: the second time finds them already there. Returns how many took them.
pub fn on_subscriber(store: &Store, list: &crate::store::mailing::List, subscriber: &crate::store::mailing::Subscriber, clicked: Option<&str>) -> usize {
    if subscriber.status != "active" {
        return 0;
    }
    let Ok(starts) = store.list_starts(list.id) else { return 0 };
    let tags = subscriber.tags();
    let clicked = clicked.map(str::to_lowercase);
    let mut taken = 0;
    let mut seen = std::collections::HashSet::new();
    for start in starts {
        let fits = match (start.kind.as_str(), clicked.as_deref()) {
            ("joined", None) => true,
            ("tag", None) => tags.iter().any(|tag| tag.eq_ignore_ascii_case(&start.value)),
            ("clicked", Some(url)) => url.contains(&start.value.to_lowercase()),
            _ => false,
        };
        if !fits || !seen.insert(start.campaign_id) {
            continue;
        }
        let Ok(Some(campaign)) = store.campaign(start.campaign_id) else { continue };
        if campaign.user_id != list.user_id {
            continue;
        }
        let mut vars = subscriber.fields();
        vars.insert("source".into(), serde_json::Value::String(crate::i18n::word("outreach_source_list")));
        let lead = crate::store::outreach::Lead { domain: String::new(), email: subscriber.email.clone(), name: subscriber.name.clone(), vars };
        match store.add_prospect(&campaign, &lead) {
            Ok(crate::store::outreach::Added::New(_)) => {
                taken += 1;
                tracing::info!("sequence {}: {} came in from list {} ({})", campaign.id, subscriber.email, list.id, start.kind);
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("sequence {}: {} not taken in: {e:#}", campaign.id, subscriber.email),
        }
    }
    taken
}

/// A campaign as a license without the cold module runs it: one sending mailbox,
/// no rotation. The ramp-up (a gradual start for a new domain) and the opening line
/// stay: the line is then written from the person's own record, not their site (see
/// `write_openers`). The settings stay in the database: a contract license brings
/// rotation back.
pub fn warm_only(campaign: &Campaign, cold: bool) -> Campaign {
    let mut campaign = campaign.clone();
    if !cold {
        campaign.from_accounts.truncate(1);
    }
    campaign
}

/// Picks a mailbox for sending.
///
/// A reminder goes from the same mailbox as the first email: otherwise it does not
/// join the thread, and the reply comes where nobody expects it. The first
/// email goes from the least loaded one today: a hundred emails a day from one
/// address is a sure path to spam lists, while ten from ten addresses go through
/// quietly.
pub fn pick_account(store: &Store, campaign: &Campaign, before: Option<i64>) -> Result<Pick> {
    if let Some(same) = before.filter(|id| campaign.from_accounts.contains(id)) {
        let full = store.sent_today(same)? >= campaign.per_account_limit;
        return Ok(if full { Pick::Busy } else { Pick::Box(same) });
    }

    let mut best: Option<(i64, i64)> = None;
    for id in &campaign.from_accounts {
        let sent = store.sent_today(*id)?;
        if sent >= campaign.per_account_limit {
            continue;
        }
        if best.map(|(_, count)| sent < count).unwrap_or(true) {
            best = Some((*id, sent));
        }
    }

    Ok(best.map(|(id, _)| Pick::Box(id)).unwrap_or(Pick::Nobody))
}

/// Whether the pause since the campaign's last email has passed.
///
/// The pause varies from half to one and a half times: an even interval is the signature
/// of a robot. The variation is derived from the previous email's number, not from chance,
/// so that pass after pass answers the same.
fn pace_allows(campaign: &Campaign, last: Option<&Send>, now: i64) -> bool {
    let Some(last) = last else { return true };
    let jitter = (last.id.unsigned_abs() % 100) as i64;
    let gap = campaign.pace_seconds / 2 + campaign.pace_seconds * jitter / 100;
    now - last.queued_at >= gap
}

/// One campaign pass: whoever is due gets written to. Returns the number of
/// emails queued.
pub async fn run_campaign(store: &Store, campaign: &Campaign) -> Result<usize> {
    if !campaign.running() || campaign.from_accounts.is_empty() {
        return Ok(0);
    }
    let warm = warm_only(campaign, crate::license::cold(store));
    let campaign = &warm;

    let now = Utc::now();
    let stamp = now.timestamp();

    // The campaign's daily limit counts emails, not recipients:
    // one recipient can get both an email and a reminder in a day.
    if store.campaign_sent_today(campaign.id)? >= allowance(campaign, stamp) {
        return Ok(0);
    }
    if !pace_allows(campaign, store.last_campaign_send(campaign.id)?.as_ref(), stamp) {
        return Ok(0);
    }

    let steps = chain(store.campaign_steps(campaign.id)?);
    if steps.is_empty() {
        return Ok(0);
    }

    let accounts = store.all_accounts()?;
    let waits_opener = campaign.ai_opener
        && steps.first().is_some_and(uses_opener)
        && store.assistant(campaign.user_id).ok().flatten().is_some();
    // The come-back email goes to those who were postponed. Without text it does not go out.
    let comeback = store.comeback_step(campaign.id)?.filter(|step| !step.body.trim().is_empty());
    // Frequency cap: no more than one email to a person per this many days.
    let gap = store.contact_gap(campaign.user_id);

    for mut prospect in store.prospects_due(campaign.id, LOOK)? {
        let step = if prospect.status == "later" {
            // The time to come back has come. If there is a come-back email, it goes out;
            // if not, we remind the person: what to write three months after
            // "not now" is something they know, not the sequence.
            let Some(step) = comeback.as_ref() else {
                store.set_prospect_state(prospect.id, "hold", "later_due")?;
                store.log_event(prospect.id, "later_due", "")?;
                // And as a task, so that "time to come back" is visible not only
                // to whoever opened the campaign.
                give_task(store, campaign, &prospect, "later", "", "", work_end(campaign, zone_of(campaign, &prospect), now));
                continue;
            };
            step
        } else {
            // The next email of the sequence: the one that fits them and is due.
            let Some(step) = next_step(store, &steps, &mut prospect, stamp)? else {
                continue;
            };
            step
        };

        let zone = zone_of(campaign, &prospect);
        if !time_allows(campaign, zone, now) {
            continue;
        }
        // The opening line from the assistant is not ready yet: we wait for it.
        if prospect.step_done == 0 && waits_opener && prospect.opener_at.is_none() {
            continue;
        }

        // The stop list may have grown after the address was checked.
        if store.suppressed(campaign.user_id, &prospect.email)?.is_some() {
            store.set_prospect_state(prospect.id, "lost", "suppressed")?;
            store.log_event(prospect.id, "suppressed", &prospect.email)?;
            continue;
        }

        // Someone from their company has already replied, say they were added to the list
        // later. There is no point writing to them without asking the person.
        if !campaign.company_rule.is_empty() && !prospect.company.is_empty() {
            if let Some(colleague) = store.colleague_replied(prospect.id)? {
                store.set_prospect_state(prospect.id, "hold", "colleague")?;
                store.log_event(prospect.id, "colleague", &colleague)?;
                continue;
            }
        }

        // A step a person does: there is no email, they get a task for today,
        // and the recipient waits until it is done. It does not count as an email.
        if step.manual() {
            hand_over(store, campaign, step, &prospect, work_end(campaign, zone, now))?;
            continue;
        }

        // Frequency cap: another campaign wrote to this person recently, or
        // a newsletter went out; the email will wait for its day. Its own reminders
        // the campaign counts itself: they have sequence delays.
        if gap > 0 {
            if let Some(free_at) = store.last_contact(campaign.user_id, &prospect.email, campaign.id)?.map(|last| last + gap * 86400).filter(|free_at| *free_at > stamp) {
                store.postpone_prospect(prospect.id, free_at)?;
                store.log_event(prospect.id, "capped", &free_at.to_string())?;
                continue;
            }
        }

        let sends = store.sends_of(prospect.id)?;
        let before = sends.last().map(|send| send.account_id);
        let account_id = match pick_account(store, campaign, before)? {
            Pick::Box(id) => id,
            Pick::Nobody => return Ok(0),
            Pick::Busy => continue,
        };
        let Some(account) = accounts.iter().find(|a| a.id == account_id) else {
            continue;
        };

        match send_step(store, campaign, &steps, step, &prospect, account, &sends) {
            Ok(true) => return Ok(1),
            // The email could not be assembled because of the recipient's data: they wait for a decision,
            // and the queue moves on.
            Ok(false) => continue,
            Err(e) => {
                tracing::warn!("outreach: email to {} not sent: {e:#}", prospect.email);
                store.set_prospect_state(prospect.id, "hold", "error")?;
                store.log_event(prospect.id, "error", &format!("{e:#}"))?;
            }
        }
    }

    Ok(0)
}

/// Which sequence email is due for the recipient. `None` means none: the sequence
/// has ended (then the conversation ends in silence) or the next
/// suitable email is not due yet.
///
/// An email with a condition ("to those who opened", "to those who did not open") does not
/// go to someone it does not fit: it is skipped, and the next one is up.
/// The next one's due time counts from the last sent email, not from the
/// skip: two emails with the same delay and opposite conditions
/// therefore go out on the same day, each to its own.
fn next_step<'a>(store: &Store, steps: &'a [Step], prospect: &mut Prospect, stamp: i64) -> Result<Option<&'a Step>> {
    loop {
        // After the come-back email the sequence does not continue: "not now"
        // gets one email in reply, not three reminders in a row.
        let came_back = prospect.why == "comeback";
        let Some(step) = steps.iter().find(|s| s.position == prospect.step_done + 1).filter(|_| !came_back) else {
            store.set_prospect_state(prospect.id, "lost", "silent")?;
            store.log_event(prospect.id, "ended", "")?;
            return Ok(None);
        };
        if step.position == 1 || step.send_if.is_empty() {
            return Ok(Some(step));
        }
        let (opened, clicked, last) = store.engagement(prospect.id)?;
        if crate::store::outreach::step_applies(&step.send_if, opened, clicked) {
            return Ok(Some(step));
        }
        let wait = steps.iter().find(|s| s.position == step.position + 1).map(|s| s.delay_days.max(1)).unwrap_or(SILENCE_DAYS);
        let next_at = (last.unwrap_or(stamp) + wait * 86400).max(stamp);
        store.skip_step(prospect.id, step.position, next_at)?;
        store.log_event(prospect.id, "skipped", &step.position.to_string())?;
        // The next one is not due yet: we come back to it on its day.
        if next_at > stamp {
            return Ok(None);
        }
        prospect.step_done = step.position;
    }
}

/// The end of the campaign's working day today: the due time of a task the sequence
/// created: "do today", not "by such-and-such second".
fn work_end(campaign: &Campaign, zone: Option<Tz>, now: DateTime<Utc>) -> i64 {
    let hour = campaign.send_to_hour.clamp(1, 24) as u32;
    let (hour, minute) = if hour >= 24 { (23, 59) } else { (hour, 0) };
    let end = match zone {
        Some(zone) => now
            .with_timezone(&zone)
            .date_naive()
            .and_hms_opt(hour, minute, 0)
            .and_then(|at| zone.from_local_datetime(&at).earliest())
            .map(|at| at.timestamp()),
        None => now
            .with_timezone(&chrono::Local)
            .date_naive()
            .and_hms_opt(hour, minute, 0)
            .and_then(|at| chrono::Local.from_local_datetime(&at).earliest())
            .map(|at| at.timestamp()),
    };
    end.filter(|at| *at > now.timestamp()).unwrap_or(now.timestamp() + 3600)
}

/// Creates a task for the person about a recipient: a sequence step done
/// by hand, or "time to come back". The title is the step's own, and without it, by the kind
/// of task: "Call: Jane Doe". The note gets how to reach the recipient
/// appended: the address and their fields, where the phone and handle live.
///
/// If it fails, the campaign does not stop because of it: the recipient is visible
/// in it as waiting for a person even without the task.
fn give_task(store: &Store, campaign: &Campaign, prospect: &Prospect, what: &str, title: &str, notes: &str, due: i64) {
    let who = if prospect.name.trim().is_empty() { prospect.email.clone() } else { prospect.name.trim().to_string() };
    let title = if title.trim().is_empty() {
        let word = crate::i18n::dictionary(&campaign.lang).get(&format!("outreach_task_{what}")).cloned().unwrap_or_default();
        format!("{word}: {who}")
    } else {
        title.trim().to_string()
    };
    let contact = [prospect.email.clone(), fields_text(&prospect.fields())];
    let text = std::iter::once(notes.trim().to_string())
        .chain(std::iter::once(contact.iter().filter(|line| !line.trim().is_empty()).cloned().collect::<Vec<_>>().join("\n")))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if let Err(e) = store.add_prospect_task(campaign.user_id, prospect.id, &title, &text, Some(due), &campaign.name, &who) {
        tracing::warn!("outreach: task for {} not created: {e:#}", prospect.email);
    }
}

/// The note of a step a person does, for this recipient: what to
/// say or do. It is also put in the created task.
///
/// What the recipient lacks simply will not be in the note: it is read by one of
/// our own people, and a gap in it is no trouble, unlike in an email.
pub fn hand_note(campaign: &Campaign, step: &Step, prospect: &Prospect) -> String {
    render(&step.body, &Fill { prospect, campaign, unsubscribe: "", meeting: &meeting_url(campaign, "") }, &mut Vec::new())
}

/// A step a person does: instead of an email, a task, and the recipient waits.
fn hand_over(store: &Store, campaign: &Campaign, step: &Step, prospect: &Prospect, due: i64) -> Result<()> {
    let fill = Fill { prospect, campaign, unsubscribe: "", meeting: "" };
    let title = render(&step.subject, &fill, &mut Vec::new()).split_whitespace().collect::<Vec<_>>().join(" ");
    let notes = hand_note(campaign, step, prospect);
    give_task(store, campaign, prospect, &step.kind, &title, &notes, due);
    store.set_prospect_state(prospect.id, "hold", "task")?;
    store.log_event(prospect.id, "task", &step.kind)?;
    Ok(())
}

/// A manual step for a recipient is done, or skipped: the sequence moves on to
/// the next step at its time, and if there are no more steps, to waiting for
/// a reply. `false` means the recipient was not waiting for a manual step.
pub fn step_done(store: &Store, prospect_id: i64, skipped: bool) -> Result<bool> {
    let Some(prospect) = store.prospect(prospect_id)? else {
        return Ok(false);
    };
    if prospect.status != "hold" || prospect.why != "task" {
        return Ok(false);
    }
    let steps = chain(store.campaign_steps(prospect.campaign_id)?);
    let position = prospect.step_done + 1;
    let kind = steps.iter().find(|s| s.position == position).map(|s| s.kind.clone()).unwrap_or_default();
    let wait = steps.iter().find(|s| s.position == position + 1).map(|s| s.delay_days.max(1)).unwrap_or(SILENCE_DAYS);
    // Tasks first, then the recipient: otherwise the cleanup of extra tasks could
    // erase the done one, since the recipient no longer waits for a person.
    store.close_prospect_tasks(prospect.id, !skipped)?;
    store.mark_step_sent(prospect.id, position, Some(Utc::now().timestamp() + wait * 86400), "")?;
    store.log_event(prospect.id, if skipped { "task_skipped" } else { "task_done" }, &kind)?;
    Ok(true)
}

/// Words by which a funnel stage is recognised as a "meeting".
const MEETING_WORDS: [&str; 9] = ["встреч", "созвон", "звонок", "демо", "собеседован", "meeting", "call", "demo", "interview"];

/// A campaign recipient booked a meeting via the link in the email: that is a reply,
/// and a reply agreeing to a conversation. The sequence stops, as on an email;
/// on the funnel they move to a stage resembling "meeting", if there is one and
/// it is not a winning one: a win is named by a person.
pub fn booked(store: &Store, prospect: &Prospect, starts_at: i64) -> Result<()> {
    // Someone whose conversation is already with a person stays where they were: the booking
    // only gets a line in their log.
    if prospect.step_done > 0 && matches!(prospect.status.as_str(), "writing" | "hold" | "later" | "ready") {
        store.mark_replied(prospect.id, None, Utc::now().timestamp())?;
        for colleague in store.hold_colleagues(prospect.id)? {
            store.log_event(colleague, "colleague", &prospect.email)?;
        }
    }
    if let Some(campaign) = store.campaign(prospect.campaign_id)? {
        crate::hooks::booked(store, &campaign, prospect, starts_at);
        let stage = campaign
            .stages
            .iter()
            .position(|name| MEETING_WORDS.iter().any(|word| name.to_lowercase().contains(word)))
            .map(|index| index as i64 + 1)
            .filter(|stage| (*stage as usize) < campaign.stages.len());
        let now = store.prospect(prospect.id)?.map(|p| (p.status, p.stage));
        if let (Some(stage), Some((status, at))) = (stage, now) {
            if status == "replied" && at < stage {
                store.set_prospect_stage(prospect.id, stage)?;
            }
        }
    }
    store.log_event(prospect.id, "booked", &starts_at.to_string())
}

/// Assembles and queues one sequence email. `false` means the email could not be
/// assembled: the recipient lacks data, and they are put on hold until a person decides.
fn send_step(
    store: &Store,
    campaign: &Campaign,
    steps: &[Step],
    step: &Step,
    prospect: &Prospect,
    account: &Account,
    sends: &[Send],
) -> Result<bool> {
    let token = crate::store::outreach::new_token()?;
    // Which address the email's links go through: the sender domain's own address,
    // if connected, otherwise the client's shared address. One for the whole email:
    // unsubscribe, counter and clicks.
    let base = crate::links::base_for(store, &account.email);
    // Every email has a link, even when the unsubscribe header is off:
    // the person may have left an "unsubscribe here: ..." line in the footer, and
    // it must not break off at the colon.
    let link = format!("{base}/u/{token}");
    let first_subject = sends.iter().find(|send| send.step == 1).map(|send| send.subject.as_str());

    let letter = compose(campaign, steps, step, prospect, &account.signature, &link, &meeting_url(campaign, &token), first_subject);

    if !letter.missing.is_empty() {
        store.set_prospect_state(prospect.id, "hold", "gap")?;
        store.log_event(prospect.id, "gap", &letter.missing.join(", "))?;
        return Ok(false);
    }
    anyhow::ensure!(!letter.subject.trim().is_empty(), "email {} has no subject", step.position);
    anyhow::ensure!(!letter.body.trim().is_empty(), "email {} has no text", step.position);

    // A reminder goes in the same thread: replying to an email visible
    // in full with its history is easier than to a new one with the same request.
    let (in_reply_to, references) = if step.same_thread && !sends.is_empty() {
        let chain: Vec<&str> = sends.iter().map(|s| s.message_id.as_str()).filter(|id| !id.is_empty()).collect();
        (chain.last().map(|id| id.to_string()), (!chain.is_empty()).then(|| chain.join(" ")))
    } else {
        (None, None)
    };

    // One-click unsubscribe (RFC 8058): from these two headers the recipient's
    // mail program draws its own "unsubscribe" button. Gmail and Yahoo
    // do not accept list emails without them.
    let mut marks: Vec<(&'static str, String)> = Vec::new();
    if campaign.unsubscribe {
        marks.push(("List-Unsubscribe", format!("<{link}>")));
        marks.push(("List-Unsubscribe-Post", "List-Unsubscribe=One-Click".to_string()));
    }
    // The email's token: by it a "this is spam" complaint finds the email, even when
    // the mail service scrubbed the complainer's address from the report.
    marks.push((bounce::TOKEN_HEADER, token.clone()));

    // Counting opens and clicks only if the campaign asks for it: then
    // the email also goes as markup, with a counter image and links
    // through our address. Without counting it stays plain text, the way
    // a person would have written it.
    let (html, links) = if campaign.track_opens || campaign.track_clicks {
        tracked_html(&letter.body, campaign.track_clicks, campaign.track_opens, &base, &token)
    } else {
        (String::new(), Vec::new())
    };

    let outgoing = crate::smtp::Outgoing {
        from_name: account.label.clone(),
        from_addr: account.email.clone(),
        to: vec![prospect.email.clone()],
        subject: letter.subject.clone(),
        text: letter.body.clone(),
        html,
        in_reply_to,
        references,
        marks,
        ..Default::default()
    };

    let prepared = crate::smtp::build(&outgoing).context("the email could not be assembled")?;

    // A small random delay before sending: an email should not go out to the
    // second with the pass.
    let delay = (prospect.id.unsigned_abs() % 10) as i64;

    store.queue_campaign_mail(
        &crate::store::outbox::NewQueued {
            user_id: campaign.user_id,
            account_id: account.id,
            subject: letter.subject.clone(),
            recipients: prepared.recipients.clone(),
            raw: prepared.raw.clone(),
            message_id: prepared.message_id.clone(),
            send_at: Utc::now().timestamp() + delay.min(campaign.pace_seconds),
        },
        &NewSend {
            user_id: campaign.user_id,
            campaign_id: campaign.id,
            prospect_id: prospect.id,
            step: step.position,
            variant: letter.variant,
            account_id: account.id,
            to_addr: prospect.email.clone(),
            subject: letter.subject.clone(),
            message_id: prepared.message_id.clone(),
            token,
        },
        &links,
    )?;

    // The come-back email: the recipient's step stays the same, and now they wait for a reply.
    if step.position == 0 {
        store.mark_comeback_sent(prospect.id, Utc::now().timestamp() + SILENCE_DAYS * 86400, &prepared.message_id)?;
        store.count_send(account.id)?;
        store.log_event(prospect.id, "comeback", &account.email)?;
        return Ok(true);
    }

    // The next step's due time counts from sending this one. After the last
    // email the recipient waits too, for a reply: "no reply" cannot be said about an email
    // sent a minute ago.
    let wait = steps
        .iter()
        .find(|s| s.position == step.position + 1)
        .map(|s| s.delay_days.max(1))
        .unwrap_or(SILENCE_DAYS);
    let next_at = Some(Utc::now().timestamp() + wait * 86400);

    store.mark_step_sent(prospect.id, step.position, next_at, &prepared.message_id)?;
    store.count_send(account.id)?;
    store.log_event(prospect.id, "sent", &format!("{} · {}", step.position, account.email))?;

    Ok(true)
}

/// A campaign email as markup, for counting. The text is the same, paragraph for paragraph:
/// addresses in it become links, with click counting through our
/// address (except the unsubscribe link: it must lead directly), and a counter
/// image goes at the end. Returns the markup and the links in order; their numbers
/// are in the counter.
pub fn tracked_html(text: &str, clicks: bool, opens: bool, base: &str, token: &str) -> (String, Vec<String>) {
    let escape = crate::mailing::escape;
    let mut links: Vec<String> = Vec::new();
    let mut body = String::new();

    for chunk in text.replace("\r\n", "\n").split("\n\n") {
        let lines: Vec<String> = chunk
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let mut out = String::new();
                let mut rest = line;
                while let Some(at) = ["https://", "http://"].iter().filter_map(|scheme| rest.find(scheme)).min() {
                    out.push_str(&escape(&rest[..at]));
                    let tail = &rest[at..];
                    let end = tail.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"')).unwrap_or(tail.len());
                    // A dot and a bracket at the end are sentence punctuation, not part of the address.
                    let url = tail[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '»']);
                    // Nothing after "https://": these are words about addresses, not
                    // an address, so we do not make a link.
                    let scheme = if tail.starts_with("https://") { 8 } else { 7 };
                    if url.len() <= scheme {
                        out.push_str(&escape(&tail[..scheme]));
                        rest = &tail[scheme..];
                        continue;
                    }
                    let own = url.starts_with(&format!("{base}/u/"));
                    let href = if clicks && !own {
                        let n = links.iter().position(|known| known == url).unwrap_or_else(|| {
                            links.push(url.to_string());
                            links.len() - 1
                        });
                        format!("{base}/t/c/{token}/{n}")
                    } else {
                        escape(url)
                    };
                    out.push_str(&format!("<a href=\"{href}\">{}</a>", escape(url)));
                    rest = &tail[url.len()..];
                }
                out.push_str(&escape(rest));
                out
            })
            .collect();
        if !lines.is_empty() {
            body.push_str(&format!("<p>{}</p>\n", lines.join("<br>\n")));
        }
    }
    if opens {
        body.push_str(&format!("<img src=\"{base}/t/o/{token}.gif\" alt=\"\" width=\"1\" height=\"1\">\n"));
    }
    (format!("<html><body>\n{body}</body></html>\n"), links)
}

/// A campaign email was opened: a count on the email and a line in the recipient's log,
/// once. `false` means there is no email with such a token.
pub fn opened(store: &Store, token: &str) -> Result<bool> {
    let Some((prospect, first)) = store.note_send_open(token)? else {
        return Ok(false);
    };
    if first && prospect != 0 {
        store.log_event(prospect, "opened", "")?;
    }
    Ok(true)
}

/// A link in a campaign email was followed: where to send. `None` means there is no such
/// link.
pub fn clicked(store: &Store, token: &str, n: i64) -> Result<Option<String>> {
    let Some((url, prospect, first)) = store.note_send_click(token, n)? else {
        return Ok(None);
    };
    if first && prospect != 0 {
        store.log_event(prospect, "clicked", &url)?;
    }
    let lower = url.to_lowercase();
    Ok((lower.starts_with("https://") || lower.starts_with("http://")).then_some(url))
}

// ── What came back ──────────────────────────────────────────────────────

/// What outreach found in the inbox during a pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Caught {
    pub replies: usize,
    pub bounces: usize,
    pub autos: usize,
    /// DMARC reports: they are not about campaigns, but come with the same mail and
    /// are processed by the same pass.
    pub reports: usize,
    /// "This is spam" complaints: mail services' reports about campaign and
    /// newsletter emails.
    pub complaints: usize,
    /// Service emails processed in full: bounces and complaints on campaign,
    /// newsletter and site emails, DMARC reports. There is nothing left in them for a person
    /// to read; they will be removed from the inbox if the mailbox owner does not mind.
    pub tidy: Vec<i64>,
}

/// What stopped on its own because of incoming mail: what the person needs to be told.
#[derive(Debug, Clone)]
pub enum Stopped {
    Campaign(Campaign),
    Issue(crate::mailing::Halted),
}

/// How many emails we process per pass.
const MAIL_BATCH: usize = 200;

/// How many seconds we lag behind real time when processing mail.
///
/// An email lands in the index, and right after it, in the same pass, its body
/// lands on disk. Between these two steps the email is already visible, but there is nothing
/// to read in it yet: neither a bounce nor an auto-reply can be recognised. A couple of
/// seconds of lag closes this gap, and it also spares us from counting
/// "have I already seen this email of this second or not".
const MAIL_LAG: i64 = 2;

/// Processes mail that arrived after the previous pass: replies, auto-replies,
/// bounces, complaints. Returns the result and what stopped on its own because of bounces and complaints:
/// campaigns and newsletter issues.
///
/// The cursor lives in the database: a reply that arrived while the client was restarting
/// is not lost.
pub fn catch_mail(store: &Store) -> Result<(Caught, Vec<Stopped>)> {
    catch_mail_until(store, Utc::now().timestamp() - MAIL_LAG)
}

fn catch_mail_until(store: &Store, upto: i64) -> Result<(Caught, Vec<Stopped>)> {
    let mut caught = Caught::default();
    let mut halted = Vec::new();

    let Some(cursor) = store.outreach_cursor()? else {
        // First run: we do not re-read old mail.
        store.set_outreach_cursor(upto)?;
        return Ok((caught, halted));
    };

    let mut fresh = store.incoming_between(cursor, upto, MAIL_BATCH as i64)?;
    let Some(last) = fresh.last().map(|message| message.indexed_at) else {
        return Ok((caught, halted));
    };

    // The batch is full, so there is more in the database, possibly from the same
    // second as the last email of the batch. We leave that second whole for
    // the next pass: the cursor is a time, and half a second cannot be marked
    // with it. If the whole batch is one second, it is not mail but
    // an archive import: we do not look for replies in it and move on.
    let mut seen = last;
    if fresh.len() == MAIL_BATCH {
        fresh.retain(|message| message.indexed_at < last);
        seen = fresh.last().map(|message| message.indexed_at).unwrap_or(last);
    }

    for message in &fresh {
        if matches!(message.role.as_str(), "sent" | "drafts" | "trash") {
            continue;
        }

        let outcome = handle(store, message);
        // A service email we recognised and counted has nothing for a person
        // to read; a person's email is news for webhooks.
        match &outcome {
            Ok(Some(Outcome::Reply | Outcome::Auto)) | Ok(None) => {
                if message.received_at >= upto - crate::store::models::FRESH_MAIL_SECS {
                    crate::hooks::mail_received(store, message);
                }
            }
            Ok(Some(_)) if message.role == "inbox" => caught.tidy.push(message.id),
            _ => {}
        }
        match outcome {
            Ok(Some(Outcome::Reply)) => caught.replies += 1,
            Ok(Some(Outcome::Auto)) => caught.autos += 1,
            Ok(Some(Outcome::Report)) => caught.reports += 1,
            Ok(Some(Outcome::Seen)) => {}
            Ok(Some(Outcome::Bounce(campaign_id))) => {
                caught.bounces += 1;
                if let Some(campaign) = check_trouble(store, campaign_id)? {
                    halted.push(Stopped::Campaign(campaign));
                }
            }
            Ok(Some(Outcome::Complaint(campaign_id))) => {
                caught.complaints += 1;
                if let Some(campaign) = check_trouble(store, campaign_id)? {
                    halted.push(Stopped::Campaign(campaign));
                }
            }
            Ok(Some(Outcome::Mailing { complaint, halted: issue })) => {
                if complaint {
                    caught.complaints += 1;
                } else {
                    caught.bounces += 1;
                }
                halted.extend(issue.map(Stopped::Issue));
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("outreach: email {} not processed: {e:#}", message.id),
        }
    }

    store.set_outreach_cursor(seen)?;
    Ok((caught, halted))
}

enum Outcome {
    Reply,
    Auto,
    Report,
    /// A service email about our own email with nothing new: a repeat of
    /// an already counted bounce, "delivery delayed".
    Seen,
    /// A bounce, with the number of the campaign it concerns.
    Bounce(i64),
    /// A complaint on a campaign email.
    Complaint(i64),
    /// A bounce or complaint on a newsletter email, and the issue if it stopped
    /// because of it.
    Mailing { complaint: bool, halted: Option<crate::mailing::Halted> },
}

fn handle(store: &Store, message: &Incoming) -> Result<Option<Outcome>> {
    let raw = message.body_path.as_ref().and_then(|path| std::fs::read(path).ok());

    // A DMARC report is neither a reply nor a bounce: the deliverability screen reads its
    // rows. A report is accepted only in the inbox and own folders:
    // a "report" lying in spam is most likely a fake.
    if message.role != "junk" && crate::dmarc::looks_like_report(&message.subject) {
        let reports = raw.as_deref().map(crate::dmarc::read).unwrap_or_default();
        if !reports.is_empty() {
            for report in &reports {
                store.add_dmarc_rows(message.account_id, report)?;
            }
            return Ok(Some(Outcome::Report));
        }
    }

    // A complaint is also a mail service report, and it must not be counted as a bounce:
    // the address is alive, it is its owner who does not want our emails. Not taken from spam,
    // for the same reason as a DMARC report.
    if message.role != "junk" {
        if let Some(complaint) = raw.as_deref().and_then(bounce::read_complaint) {
            return on_complaint(store, message, &complaint);
        }
    }

    if let Some(bounce) = raw.as_deref().and_then(bounce::read) {
        return on_bounce(store, message, &bounce);
    }

    let Some((prospect, by_thread)) = whose(store, message)? else {
        return Ok(None);
    };

    // We have not started writing to them yet, so they could not have replied.
    if prospect.step_done == 0 {
        return Ok(None);
    }

    // This email has already been counted as a reply: the previous one or the same one landing in
    // the index a second time, which happens when it is moved to another
    // folder from a phone. The person may have put the recipient back to work since,
    // and the old email must not stop them again.
    if prospect.reply_at.is_some_and(|at| message.received_at <= at) {
        return Ok(None);
    }

    // One found by address only if the email is newer than our first:
    // an email that arrived before any campaign and got into the index now
    // (moving an old mailbox) cannot be a reply to it. One found
    // by thread has no such question: it refers to our email itself.
    if !by_thread {
        let first = store.sends_of(prospect.id)?.first().map(|send| send.queued_at).unwrap_or(i64::MAX);
        if message.received_at < first - 600 {
            return Ok(None);
        }
    }

    let headers = raw.as_deref().map(crate::imap::sync::unfolded_headers).unwrap_or_default();
    if bounce::is_auto_reply(&headers, &message.subject) {
        return on_auto(store, &prospect, message);
    }

    // The conversation is already with a person: new emails in it do not concern the sequence.
    // Someone silent until the end of the sequence who replied afterwards is another matter: that is
    // a reply, just a late one.
    // Someone postponed who wrote before the due date too: there is no need to come back
    // to them, they came back themselves.
    let listening = matches!(prospect.status.as_str(), "writing" | "ready" | "hold" | "later")
        || (prospect.status == "lost" && prospect.why == "silent");
    if !listening {
        return Ok(None);
    }

    let text = raw.as_deref().map(crate::mailview::plain_text).unwrap_or_default();
    let Some(campaign) = store.campaign(prospect.campaign_id)? else {
        return Ok(None);
    };

    // A request not to write. We put them on the stop list and stop everything
    // going to this address, not only this campaign.
    if bounce::asks_out(&text) {
        opt_out(store, &campaign, &prospect, "asked", &message.from_addr)?;
        return Ok(Some(Outcome::Reply));
    }

    store.mark_replied(prospect.id, Some(message.id), message.received_at)?;
    let from_other = !message.from_addr.eq_ignore_ascii_case(&prospect.email);
    let detail = if by_thread && from_other { message.from_addr.clone() } else { String::new() };
    store.log_event(prospect.id, "replied", &detail)?;
    // A company with a rule: one replied, so colleagues get no more emails
    // until a person decides whether to continue with them.
    for colleague in store.hold_colleagues(prospect.id)? {
        store.log_event(colleague, "colleague", &prospect.email)?;
    }
    crate::hooks::replied(store, &campaign, &prospect, message);
    tracing::info!("outreach: {} replied, sequence stopped", prospect.domain);

    Ok(Some(Outcome::Reply))
}

/// Whose reply this is. The second value is whether it was found by the email's thread.
///
/// Three ways, from exact to approximate. By thread: the email refers
/// to our `Message-ID`, which also finds a reply from another address. By
/// address: people very often reply with a new email rather than the
/// "reply" button. By domain: a colleague of the recipient replied from their own address, but
/// only for company domains: gmail.com has a billion "colleagues".
fn whose(store: &Store, message: &Incoming) -> Result<Option<(Prospect, bool)>> {
    let mut ids: Vec<String> = Vec::new();
    for id in std::iter::once(message.in_reply_to.as_str()).chain(message.refs.split_whitespace()) {
        let id = id.trim().trim_matches(['<', '>']).to_string();
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    if let Some(send) = store.send_by_message(&ids)? {
        if let Some(prospect) = store.prospect(send.prospect_id)? {
            return Ok(Some((prospect, true)));
        }
    }

    if message.from_addr.is_empty() {
        return Ok(None);
    }
    if let Some(prospect) = store.prospect_by_sender(message.account_id, &message.from_addr)? {
        return Ok(Some((prospect, false)));
    }

    let domain = message.from_addr.rsplit_once('@').map(|(_, host)| host.to_lowercase()).unwrap_or_default();
    if domain.is_empty() || crate::logos::is_public_mail(&domain) {
        return Ok(None);
    }
    Ok(store
        .prospect_by_domain(message.account_id, &domain, message.received_at)?
        .map(|prospect| (prospect, false)))
}

/// An auto-reply: the person is away. We do not stop the sequence, but
/// push the reminder back: there is nobody to read it now.
fn on_auto(store: &Store, prospect: &Prospect, message: &Incoming) -> Result<Option<Outcome>> {
    if prospect.status != "writing" {
        return Ok(None);
    }
    store.postpone_prospect(prospect.id, Utc::now().timestamp() + AWAY_DAYS * 86400)?;
    if store.last_event(prospect.id)?.as_deref() != Some("auto") {
        store.log_event(prospect.id, "auto", &message.subject)?;
    }
    Ok(Some(Outcome::Auto))
}

/// A bounce: we look for the email it came for and act on the outcome.
fn on_bounce(store: &Store, message: &Incoming, bounce: &bounce::Bounce) -> Result<Option<Outcome>> {
    let month_ago = Utc::now().timestamp() - 30 * 86400;

    let mut send = match &bounce.original_id {
        Some(id) => store.send_by_message(std::slice::from_ref(id))?,
        None => None,
    };
    // The bounce named the email, and it is a newsletter email: looking for "the last
    // campaign email to this address" is no longer allowed: the same person could
    // have been written to by a campaign too, and the bounce would go to it.
    let named_mailing = send.is_none()
        && bounce.original_id.as_ref().is_some_and(|id| {
            store.delivery_by_message(std::slice::from_ref(id)).ok().flatten().is_some()
                || store.api_send_by_message(id).ok().flatten().is_some()
        });
    if send.is_none() && !named_mailing {
        for address in &bounce.recipients {
            send = store.last_send_to(message.account_id, address, month_ago)?;
            if send.is_some() {
                break;
            }
        }
    }
    let Some(send) = send else {
        // Not a campaign email: possibly a newsletter email.
        return Ok(match crate::mailing::on_bounce(store, message.account_id, bounce)? {
            crate::mailing::Returned::Counted(halted) => Some(Outcome::Mailing { complaint: false, halted }),
            crate::mailing::Returned::Known => Some(Outcome::Seen),
            crate::mailing::Returned::NotOurs => None,
        });
    };
    let Some(prospect) = store.prospect(send.prospect_id)? else {
        return Ok(None);
    };
    let Some(campaign) = store.campaign(send.campaign_id)? else {
        return Ok(None);
    };

    let detail = [bounce.status.as_str(), bounce.reason.as_str()]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" · ");

    if bounce.fate == Fate::Delayed {
        // The server is still trying: we decide nothing, only mark it.
        if store.last_event(prospect.id)?.as_deref() != Some("delayed") {
            store.log_event(prospect.id, "delayed", &detail)?;
        }
        return Ok(Some(Outcome::Seen));
    }

    // A bounce on one email can come twice: the second time is not counted.
    if !store.mark_send_bounced(send.id, bounce.fate.as_str())? {
        return Ok(Some(Outcome::Seen));
    }

    let why = match bounce.fate {
        Fate::Hard => "bounced",
        Fate::Blocked => "blocked",
        _ => "undelivered",
    };
    // A bounce does not touch a recipient people are already talking to.
    if matches!(prospect.status.as_str(), "writing" | "ready" | "hold" | "later") {
        store.set_prospect_state(prospect.id, "lost", why)?;
    }
    store.log_event(prospect.id, why, &detail)?;

    // The address does not exist, so it goes to the stop list: neither this campaign nor the next will
    // write to it again. A "you look like spam" refusal does not bury the address.
    if bounce.fate == Fate::Hard {
        store.suppress(campaign.user_id, &send.to_addr, "bounced", &detail)?;
        for other in store.stop_prospects(campaign.user_id, &send.to_addr, "bounced")? {
            store.log_event(other, "bounced", &detail)?;
        }
    }

    tracing::info!("outreach: bounce from {} ({})", send.to_addr, bounce.fate.as_str());
    Ok(Some(Outcome::Bounce(campaign.id)))
}

/// A complaint: the recipient pressed "this is spam". Whose email it is, a newsletter's or
/// a campaign's, we learn by the token, the Message-ID or the address.
fn on_complaint(store: &Store, message: &Incoming, complaint: &bounce::Complaint) -> Result<Option<Outcome>> {
    match crate::mailing::on_complaint(store, message.account_id, complaint)? {
        crate::mailing::Returned::Counted(halted) => return Ok(Some(Outcome::Mailing { complaint: true, halted })),
        crate::mailing::Returned::Known => return Ok(Some(Outcome::Seen)),
        crate::mailing::Returned::NotOurs => {}
    }

    let mut send = match &complaint.token {
        Some(token) => store.send_by_token(token)?,
        None => None,
    };
    if send.is_none() {
        if let Some(id) = &complaint.original_id {
            send = store.send_by_message(std::slice::from_ref(id))?;
        }
    }
    let Some(send) = send else {
        return Ok(None);
    };
    // A complaint on one email can come twice: the second time is not counted.
    if !store.mark_send_bounced(send.id, "complaint")? {
        return Ok(None);
    }

    // We never write to the complainer again: neither this campaign nor another.
    store.suppress(send.user_id, &send.to_addr, "complained", "")?;
    for other in store.stop_prospects(send.user_id, &send.to_addr, "complained")? {
        store.log_event(other, "complained", "")?;
    }
    if let Some(prospect) = store.prospect(send.prospect_id)? {
        if !matches!(prospect.status.as_str(), "agreed" | "placed" | "lost") {
            store.set_prospect_state(prospect.id, "lost", "complained")?;
            store.log_event(prospect.id, "complained", "")?;
        }
    }
    tracing::warn!("outreach: complaint from {}", send.to_addr);
    Ok(Some(Outcome::Complaint(send.campaign_id)))
}

/// The recipient no longer wants emails: to the stop list and out of all campaigns.
/// `why` is how they said it: `unsubscribed` (pressed the link) or `asked`
/// (asked in a reply).
pub fn opt_out(store: &Store, campaign: &Campaign, prospect: &Prospect, why: &str, detail: &str) -> Result<()> {
    if !prospect.email.is_empty() {
        store.suppress(campaign.user_id, &prospect.email, why, &campaign.name)?;
        for other in store.stop_prospects(campaign.user_id, &prospect.email, "unsubscribed")? {
            if other != prospect.id {
                store.log_event(other, why, detail)?;
            }
        }
    }
    // Unsubscribing does not cancel an agreement or a placed link: they will get no more
    // emails, but what is done stays done.
    if !matches!(prospect.status.as_str(), "agreed" | "placed") {
        store.set_prospect_state(prospect.id, "lost", "unsubscribed")?;
    }
    store.log_event(prospect.id, why, detail)?;
    tracing::info!("outreach: {} unsubscribed ({why})", prospect.email);
    Ok(())
}

/// Whether it is time for the campaign to stop on its own: emails bounce.
///
/// Bounces are what mail services judge a sender by. A campaign
/// that keeps sending while every tenth email comes back ruins the domain's
/// reputation for months in a day. We stop and tell the person.
/// Returns the campaign if it stopped right now.
pub fn check_trouble(store: &Store, campaign_id: i64) -> Result<Option<Campaign>> {
    let Some(campaign) = store.campaign(campaign_id)? else {
        return Ok(None);
    };
    if !campaign.running() || campaign.bounce_stop <= 0 {
        return Ok(None);
    }

    let (sent, bad) = store.recent_trouble(campaign.id, TROUBLE_WINDOW)?;
    // On a small number of emails a percentage means nothing: one email out of three
    // is 33%, but not trouble yet. Five bounces are trouble at any count.
    let over = if sent >= 20 { bad * 100 >= campaign.bounce_stop * sent } else { bad >= 5 };
    if !over {
        return Ok(None);
    }

    if store.halt_campaign(campaign.id, &format!("bounces:{bad}:{sent}"))? {
        tracing::warn!("outreach '{}': stopped itself, {bad} bounces of {sent}", campaign.name);
        return store.campaign(campaign.id);
    }
    Ok(None)
}

// ── The send queue reports how it ended ─────────────────────────────────

/// The server accepted a campaign email.
pub fn on_sent(store: &Store, outbox_id: i64) -> Result<()> {
    let Some(send) = store.send_by_outbox(outbox_id)? else {
        return Ok(());
    };
    let was_failed = send.failed.is_some();
    store.mark_send_left(send.id)?;

    // An email the server first refused went out on a second attempt
    // (the person pressed "send now"): the recipient returns to the sequence.
    if was_failed {
        if let Some(prospect) = store.prospect(send.prospect_id)? {
            if prospect.status == "hold" && prospect.why == "unsent" && send.step == 0 {
                // The come-back email: after it comes not the next email but waiting for a reply.
                store.mark_comeback_sent(prospect.id, Utc::now().timestamp() + SILENCE_DAYS * 86400, "")?;
            } else if prospect.status == "hold" && prospect.why == "unsent" {
                let next = chain(store.campaign_steps(send.campaign_id)?)
                    .into_iter()
                    .find(|s| s.position == send.step + 1)
                    .map(|s| Utc::now().timestamp() + s.delay_days.max(1) * 86400);
                store.resume_prospect(prospect.id, next)?;
            }
        }
    }
    Ok(())
}

/// The sending server did not accept a campaign email, for good. Returns
/// the campaign if it stopped because of it.
pub fn on_failed(store: &Store, outbox_id: i64, error: &str) -> Result<Option<Campaign>> {
    let Some(send) = store.send_by_outbox(outbox_id)? else {
        return Ok(None);
    };
    store.mark_send_failed(send.id, error)?;

    let Some(prospect) = store.prospect(send.prospect_id)? else {
        return Ok(None);
    };

    // The sending server rejected the recipient itself: the same bounce,
    // just immediate. Everything else is trouble on our side: password, network,
    // server limit; the recipient is not at fault and waits for a decision.
    let lower = error.to_lowercase();
    let unknown = ["5.1.1", "5.1.2", "5.1.3", "5.1.10", "user unknown", "no such user", "unknown user", "does not exist"]
        .iter()
        .any(|sign| lower.contains(sign));

    if unknown {
        store.mark_send_bounced(send.id, Fate::Hard.as_str())?;
        if matches!(prospect.status.as_str(), "writing" | "ready" | "hold" | "later") {
            store.set_prospect_state(prospect.id, "lost", "bounced")?;
        }
        store.log_event(prospect.id, "bounced", error)?;
        if let Some(campaign) = store.campaign(send.campaign_id)? {
            store.suppress(campaign.user_id, &send.to_addr, "bounced", error)?;
        }
    } else {
        if matches!(prospect.status.as_str(), "writing" | "ready") {
            store.set_prospect_state(prospect.id, "hold", "unsent")?;
        }
        store.log_event(prospect.id, "unsent", error)?;
    }

    check_trouble(store, send.campaign_id)
}

/// A campaign email was taken off sending by hand. It did not go out: the recipient's step
/// is returned, and they wait for a decision: since a person stepped in, it is theirs to decide.
pub fn on_cancelled(store: &Store, outbox_id: i64) -> Result<()> {
    let Some(send) = store.send_by_outbox(outbox_id)? else {
        return Ok(());
    };
    if store.undo_send(send.id)?.is_some() {
        store.set_prospect_state(send.prospect_id, "hold", "cancelled")?;
        store.log_event(send.prospect_id, "cancelled", &send.step.to_string())?;
    }
    Ok(())
}

// ── Address checks ──────────────────────────────────────────────────────

/// Checks the addresses of recipients not written to yet. Returns how many
/// it looked at.
pub async fn check_addresses(store: &Store) -> Result<usize> {
    let waiting = store.prospects_to_check(CHECKS)?;
    let mut campaigns: std::collections::HashMap<i64, Option<Campaign>> = std::collections::HashMap::new();

    for prospect in &waiting {
        let campaign = match campaigns.get(&prospect.campaign_id) {
            Some(known) => known.clone(),
            None => {
                let found = store.campaign(prospect.campaign_id)?;
                campaigns.insert(prospect.campaign_id, found.clone());
                found
            }
        };
        let Some(campaign) = campaign else { continue };

        if let Err(e) = check_address(store, &campaign, prospect).await {
            tracing::warn!("outreach: address {} not verified: {e:#}", prospect.email);
            // The check broke through no fault of the address: we let it through,
            // otherwise one failure stops the whole campaign.
            store.mark_checked(prospect.id)?;
        }
    }

    Ok(waiting.len())
}

async fn check_address(store: &Store, campaign: &Campaign, prospect: &Prospect) -> Result<()> {
    let lost = |why: &str, detail: &str| -> Result<()> {
        store.set_prospect_state(prospect.id, "lost", why)?;
        store.log_event(prospect.id, why, detail)?;
        Ok(())
    };

    if store.suppressed(campaign.user_id, &prospect.email)?.is_some() {
        return lost("suppressed", &prospect.email);
    }

    // The address form is always checked: an email to a "non-address" will not
    // even assemble. The rest only if the campaign asks.
    let verdict = match verify::shape(&prospect.email) {
        Verdict::Shape => Verdict::Shape,
        other if campaign.verify => other,
        _ => Verdict::Good,
    };
    match &verdict {
        Verdict::Good => {}
        Verdict::Typo(right) => return lost(verdict.why(), right),
        other => return lost(other.why(), &prospect.email),
    }

    if campaign.verify {
        let host = prospect.email.rsplit_once('@').map(|(_, host)| host.to_string()).unwrap_or_default();
        // `dig` waits for the network: it belongs in the blocking-work thread pool.
        let answer = tokio::task::spawn_blocking(move || verify::accepts_mail(&host)).await?;
        if answer == Some(false) {
            return lost(Verdict::NoMail.why(), &prospect.email);
        }
    }

    // They have written to us themselves: a cold email to an acquaintance is not something to
    // trust to a robot. A person decides.
    if campaign.skip_known && store.wrote_to_us(campaign.user_id, &prospect.email)? {
        store.set_prospect_state(prospect.id, "hold", "known")?;
        store.log_event(prospect.id, "known", &prospect.email)?;
        // The mark stays: having put them back to work, the person does not repeat the check.
        return store.mark_checked(prospect.id);
    }

    store.mark_checked(prospect.id)
}

// ── The assistant: opening lines and reply sorting ──────────────────────

/// Writes the opening lines of emails for those whose first email has not gone out yet.
pub async fn write_openers(store: &Store, key: &MasterKey) -> Result<usize> {
    // Reading a stranger's site is part of the cold module. Without it the line is
    // written from what the person's own record says: fields they gave, the source.
    let cold = crate::license::cold(store);
    let mut done = 0usize;

    for prospect in store.prospects_wanting_opener(ASKS)? {
        let Some(campaign) = store.campaign(prospect.campaign_id)? else { continue };
        let steps = chain(store.campaign_steps(campaign.id)?);
        let Some(first) = steps.first().filter(|step| uses_opener(step)) else {
            // The template does not ask for an opening line, so there is no need to write one.
            store.set_opener(prospect.id, "")?;
            continue;
        };
        let Some(access) = crate::assist::access_of(store, key, campaign.user_id)? else {
            // No key: the email does not wait for an opening line (see `run_campaign`).
            continue;
        };

        let variant = if first.has_b() { prospect.variant() } else { 0 };
        // Without the cold module: from the person's own record, never from their site.
        let line = if !cold {
            let record = fields_text(&prospect.fields());
            if record.trim().is_empty() {
                String::new()
            } else {
                match crate::assist::opener_from_record(&access, &prospect.name, &record, first.text(variant).1).await {
                    Ok(line) => line,
                    Err(e) => {
                        tracing::warn!("outreach: first line for {} not written: {e:#}", prospect.email);
                        String::new()
                    }
                }
            }
        // There is nothing to say about a site on a shared mail domain: it is not the
        // recipient's site but the mail they use.
        } else if crate::logos::is_public_mail(&prospect.domain) {
            String::new()
        } else {
            match crate::prospecting::site_notes(&prospect.domain).await {
                Ok(notes) if !notes.trim().is_empty() => {
                    match crate::assist::opener(&access, &prospect.domain, &notes, first.text(variant).1).await {
                        Ok(line) => line,
                        Err(e) => {
                            tracing::warn!("outreach: first line for {} not written: {e:#}", prospect.domain);
                            String::new()
                        }
                    }
                }
                Ok(_) => String::new(),
                Err(e) => {
                    tracing::debug!("outreach: site {} not read: {e:#}", prospect.domain);
                    String::new()
                }
            }
        };

        store.set_opener(prospect.id, &line)?;
        if !line.is_empty() {
            store.log_event(prospect.id, "opener", &line)?;
        }
        done += 1;
    }

    Ok(done)
}

/// Sorts replies: who is interested, who declined, who asks not to be written to.
pub async fn sort_replies(store: &Store, key: &MasterKey) -> Result<usize> {
    let mut done = 0usize;

    for prospect in store.replies_to_sort(ASKS)? {
        let Some(campaign) = store.campaign(prospect.campaign_id)? else { continue };
        let Some(access) = crate::assist::access_of(store, key, campaign.user_id)? else { continue };

        let text = prospect
            .reply_id
            .and_then(|id| store.body_path(id).ok().flatten())
            .and_then(|path| std::fs::read(path).ok())
            .map(|raw| crate::mailview::plain_text(&raw))
            .unwrap_or_default();
        let own = bounce::own_text(&text);
        if own.trim().is_empty() {
            store.set_reply_sort(prospect.id, "other", "")?;
            continue;
        }

        let language = if campaign.lang == "ru" { "Russian" } else { "English" };
        let sorted = match crate::assist::sort_reply(&access, &own, language).await {
            Ok(sorted) => sorted,
            Err(e) => {
                tracing::warn!("outreach: reply {} not classified: {e:#}", prospect.email);
                // We do not ask a second time: the service is either unavailable or
                // declined, and minute after minute that will not change.
                store.set_reply_sort(prospect.id, "other", "")?;
                continue;
            }
        };

        store.set_reply_sort(prospect.id, &sorted.kind, &sorted.brief)?;
        store.log_event(prospect.id, "sorted", &format!("{} · {}", sorted.kind, sorted.brief))?;

        // The person may have decided what to do with the recipient themselves since then,
        // and then their decision outranks the assistant's guess.
        if prospect.status == "replied" {
            match sorted.kind.as_str() {
                "unsubscribe" => opt_out(store, &campaign, &prospect, "asked", &prospect.email)?,
                "declined" => store.set_prospect_state(prospect.id, "lost", "declined")?,
                // An auto-reply that did not give itself away by headers: the person
                // did not read the email. The recipient returns to the sequence, to
                // the next email but later, and if there are no more emails,
                // to waiting for a real reply.
                "auto" => {
                    // An auto-reply to the come-back email: we keep waiting for a real reply,
                    // since the come-back has no next email.
                    let came_back = store.sends_of(prospect.id)?.last().is_some_and(|send| send.step == 0);
                    let has_next = !came_back
                        && chain(store.campaign_steps(campaign.id)?)
                            .iter()
                            .any(|s| s.position == prospect.step_done + 1);
                    let at = Utc::now().timestamp() + if has_next { AWAY_DAYS } else { SILENCE_DAYS } * 86400;
                    if came_back {
                        store.mark_comeback_sent(prospect.id, at, "")?;
                    } else {
                        store.resume_prospect(prospect.id, Some(at))?;
                    }
                }
                // "Not now": a campaign that can come back
                // postpones them itself, until the time named in the reply
                // ("write in March"), and without one, for its own period.
                "later" => {
                    let own = store.comeback_step(campaign.id)?.map(|step| step.delay_days).unwrap_or(0);
                    if own > 0 {
                        let days = if sorted.days > 0 { sorted.days } else { own };
                        let at = Utc::now().timestamp() + days * 86400;
                        store.set_prospect_later(prospect.id, at)?;
                        store.log_event(prospect.id, "later", &at.to_string())?;
                    }
                }
                _ => {}
            }
        }
        done += 1;
    }

    Ok(done)
}

// ── Recipient list ──────────────────────────────────────────────────────

/// How many recipients we take from one list. More is no longer pasting by
/// hand but an export of someone else's database; the campaign has a daily limit for that,
/// and it would take months to get through five thousand.
pub const MAX_LEADS: usize = 5000;

/// What a spreadsheet column means.
enum Column {
    Email,
    Domain,
    Name,
    First,
    Last,
    /// An own field: it goes into the email as a variable with the same name.
    Own(String),
}

fn column_of(header: &str) -> Column {
    let name = header.trim().trim_matches('"').trim();
    match name.to_lowercase().replace('_', " ").as_str() {
        "email" | "e-mail" | "mail" | "email address" | "e-mail address" | "emailaddress" | "subscriber" | "subscriber email"
        | "почта" | "адрес" | "емейл" | "эл. почта" | "электронная почта" => Column::Email,
        "domain" | "site" | "website" | "web" | "url" | "сайт" | "домен" | "адрес сайта" => Column::Domain,
        "name" | "full name" | "fullname" | "contact" | "имя" | "контакт" | "фио" => Column::Name,
        // Mailchimp writes FNAME/LNAME, Brevo FIRSTNAME/LASTNAME, others first_name.
        "first name" | "firstname" | "fname" | "first" | "given name" => Column::First,
        "last name" | "lastname" | "lname" | "last" | "family name" | "surname" | "фамилия" => Column::Last,
        _ => Column::Own(name.to_string()),
    }
}

/// Parses a pasted recipient list: a table with a header, or
/// lines in any shape. Returns the recipients and the number of lines that
/// yielded nothing.
///
/// A table is what any database exports: the first line names the
/// columns, the separator is a comma, a semicolon or a tab (that is how
/// a copy from Excel is pasted). The address, site and name columns
/// are recognised by name; the rest become the recipient's own fields and
/// are filled into the email: a `company` column is `{{company}}`.
///
/// Without a header, one line per recipient, words in any order: "site
/// address name", one address, one domain. Parsing someone else's format is the
/// machine's job.
pub fn read_leads(text: &str) -> (Vec<crate::store::outreach::Lead>, usize) {
    read_people(text, MAX_LEADS)
}

/// The same with a given limit: a newsletter subscriber list is imported
/// whole, and five thousand is too tight for it.
pub fn read_people(text: &str, cap: usize) -> (Vec<crate::store::outreach::Lead>, usize) {
    let text = text.trim_start_matches('\u{feff}');
    let first = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("");

    let delimiter = ['\t', ';', ',']
        .into_iter()
        .map(|mark| (first.matches(mark).count(), mark))
        .filter(|(count, _)| *count > 0)
        .max_by_key(|(count, _)| *count)
        .map(|(_, mark)| mark);

    if let Some(delimiter) = delimiter {
        let rows = table(text, delimiter, cap);
        if let Some(head) = rows.first() {
            let columns: Vec<Column> = head.iter().map(|cell| column_of(cell)).collect();
            if columns.iter().any(|column| matches!(column, Column::Email | Column::Domain)) {
                return from_table(&rows[1..], &columns, cap);
            }
        }
    }

    from_lines(text, cap)
}

/// Reads a table: quotes around a field, a doubled quote inside, a line break
/// within quotes, the way Excel writes it.
fn table(text: &str, delimiter: char, cap: usize) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cell.push('"');
                chars.next();
            }
            '"' if quoted => quoted = false,
            '"' if cell.trim().is_empty() => {
                cell.clear();
                quoted = true;
            }
            ch if ch == delimiter && !quoted => row.push(std::mem::take(&mut cell).trim().to_string()),
            '\r' if !quoted => {}
            '\n' if !quoted => {
                row.push(std::mem::take(&mut cell).trim().to_string());
                if row.iter().any(|cell| !cell.is_empty()) {
                    rows.push(std::mem::take(&mut row));
                } else {
                    row.clear();
                }
                if rows.len() > cap {
                    return rows;
                }
            }
            ch => cell.push(ch),
        }
    }
    row.push(cell.trim().to_string());
    if row.iter().any(|cell| !cell.is_empty()) {
        rows.push(row);
    }
    rows
}

fn from_table(rows: &[Vec<String>], columns: &[Column], cap: usize) -> (Vec<crate::store::outreach::Lead>, usize) {
    let mut leads = Vec::new();
    let mut skipped = 0usize;

    for row in rows.iter().take(cap) {
        let mut lead = crate::store::outreach::Lead::default();
        let (mut first, mut last) = (String::new(), String::new());

        for (cell, column) in row.iter().zip(columns) {
            let cell = cell.trim();
            if cell.is_empty() {
                continue;
            }
            match column {
                Column::Email => lead.email = cell.trim_matches(['<', '>']).to_lowercase(),
                Column::Domain => lead.domain = cell.to_string(),
                Column::Name => lead.name = cell.to_string(),
                Column::First => first = cell.to_string(),
                Column::Last => last = cell.to_string(),
                Column::Own(key) if !key.is_empty() => {
                    lead.vars.insert(key.clone(), serde_json::Value::String(cell.to_string()));
                }
                Column::Own(_) => {}
            }
        }
        if lead.name.is_empty() {
            lead.name = format!("{first} {last}").trim().to_string();
        }

        let has_email = lead.email.contains('@');
        if !has_email {
            lead.email.clear();
        }
        if has_email || looks_like_domain(&crate::store::outreach::clean_domain(&lead.domain)) {
            leads.push(lead);
        } else {
            skipped += 1;
        }
    }

    (leads, skipped)
}

fn from_lines(text: &str, cap: usize) -> (Vec<crate::store::outreach::Lead>, usize) {
    let mut leads = Vec::new();
    let mut skipped = 0usize;

    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()).take(cap) {
        let mut lead = crate::store::outreach::Lead::default();
        let mut name: Vec<&str> = Vec::new();

        for word in line.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';')) {
            let word = word.trim_matches(['<', '>', '"', '\'', '(', ')']);
            if word.is_empty() {
                continue;
            }
            if word.contains('@') && lead.email.is_empty() {
                lead.email = word.trim_end_matches(['.', ':']).to_lowercase();
            } else if lead.domain.is_empty()
                && name.is_empty()
                && looks_like_domain(&crate::store::outreach::clean_domain(word))
            {
                lead.domain = word.to_string();
            } else {
                name.push(word);
            }
        }
        lead.name = name.join(" ");

        if lead.email.is_empty() && lead.domain.is_empty() {
            skipped += 1;
        } else {
            leads.push(lead);
        }
    }

    (leads, skipped)
}

/// Whether a word looks like a site name: a dot inside and a zone of letters. "S." in
/// "Olga S." is not a site.
fn looks_like_domain(word: &str) -> bool {
    let labels: Vec<&str> = word.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| !label.is_empty() && label.chars().all(|c| c.is_alphanumeric() || c == '-'))
        && labels.last().is_some_and(|zone| zone.chars().count() >= 2 && zone.chars().all(char::is_alphabetic))
}

/// The recipient's own fields as text, one "name: value" line each, the way a
/// person edits them.
pub fn fields_text(fields: &serde_json::Map<String, serde_json::Value>) -> String {
    fields
        .iter()
        .map(|(key, value)| match value {
            serde_json::Value::String(text) => format!("{key}: {text}"),
            other => format!("{key}: {other}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The reverse: text of "name: value" lines into fields.
pub fn read_fields(text: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        let (key, value) = (key.trim(), value.trim());
        if !key.is_empty() && !value.is_empty() && fields.len() < 40 {
            fields.insert(key.chars().take(60).collect(), serde_json::Value::String(value.chars().take(500).collect()));
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::messages::NewMessage;
    use crate::store::models::{FolderRole, Role, Security};
    use crate::store::outreach::{Added, CampaignEdit, Lead};
    use crate::store::users::NewAccount;

    /// A folder for the test's raw emails: it cleans up after itself.
    struct Bodies(std::path::PathBuf);

    impl Bodies {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("mailrust-outreach-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Bodies {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// An in-memory stand: a person, their mailbox, the inbox and a campaign ready
    /// to write at any hour.
    struct Stand {
        store: Store,
        user: i64,
        account: i64,
        inbox: i64,
        campaign: i64,
        bodies: Bodies,
        uid: std::cell::Cell<u32>,
        /// The stand's clock: each incoming email lands in the index in its own
        /// second, in order, as in real life, only without the waiting.
        clock: std::cell::Cell<i64>,
    }

    fn mailbox(store: &Store, user: i64, email: &str) -> i64 {
        store
            .create_account(
                &MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: "Sales".into(),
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
    }

    fn stand(kind: &str) -> Stand {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let account = mailbox(&store, user, "derek@fornax.test");
        let inbox = store.upsert_folder(account, "INBOX", "INBOX", "/", Some(FolderRole::Inbox), true, Some(1)).unwrap().0;
        store.upsert_folder(account, "Sent", "Sent", "/", Some(FolderRole::Sent), true, Some(1)).unwrap();

        let campaign = store
            .create_campaign(user, "Trial", "https://fornax.test/vin", kind, "en", "", "Unsubscribe: {{unsubscribe}}")
            .unwrap();
        store
            .update_campaign(
                user,
                campaign,
                &CampaignEdit {
                    name: "Trial".into(),
                    target_url: "https://fornax.test/vin".into(),
                    from_accounts: vec![account],
                    daily_limit: 100,
                    per_account_limit: 100,
                    send_from_hour: 0,
                    send_to_hour: 24,
                    skip_weekend: false,
                    pace_seconds: 30,
                    footer: "Unsubscribe: {{unsubscribe}}".into(),
                    unsubscribe: true,
                    skip_known: true,
                    bounce_stop: 8,
                    ..Default::default()
                },
            )
            .unwrap();
        // The pause between emails is tested separately; here it would get in the way.
        store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET pace_seconds = 0", [])?)).unwrap();
        store.set_campaign_status(user, campaign, "running").unwrap();

        let clock = std::cell::Cell::new(Utc::now().timestamp() - 1000);
        let stand = Stand { store, user, account, inbox, campaign, bodies: Bodies::new(), uid: std::cell::Cell::new(0), clock };
        stand.step(1, "Question about {{domain}}", "Hello, {{name|there}}!\n\nWriting about {{domain}}.", true);
        stand.step(2, "", "A reminder about my email.", true);
        // The cursor of processed mail is put in its place, in the past:
        // the test's emails land in the index now, and it lags by seconds.
        stand.store.set_outreach_cursor(Utc::now().timestamp() - 3600).unwrap();
        stand
    }

    impl Stand {
        fn campaign(&self) -> Campaign {
            self.store.campaign(self.campaign).unwrap().unwrap()
        }

        fn step(&self, position: i64, subject: &str, body: &str, same_thread: bool) {
            self.store
                .save_step(
                    self.campaign,
                    &Step {
                        position,
                        delay_days: if position == 1 { 0 } else { 4 },
                        subject: subject.into(),
                        body: body.into(),
                        same_thread,
                        subject_b: String::new(),
                        body_b: String::new(),
                        send_if: String::new(),
                        kind: String::new(),
                    },
                )
                .unwrap();
        }

        /// An email with a condition and a delay: "this many days later to those who opened".
        fn branch(&self, position: i64, delay_days: i64, send_if: &str, body: &str) {
            self.store
                .save_step(
                    self.campaign,
                    &Step {
                        position,
                        delay_days,
                        subject: String::new(),
                        body: body.into(),
                        same_thread: true,
                        subject_b: String::new(),
                        body_b: String::new(),
                        send_if: send_if.into(),
                        kind: String::new(),
                    },
                )
                .unwrap();
        }

        /// A step a person does: a call, a message, another task.
        fn manual(&self, position: i64, kind: &str, title: &str, note: &str) {
            self.store
                .save_step(
                    self.campaign,
                    &Step {
                        position,
                        delay_days: 4,
                        subject: title.into(),
                        body: note.into(),
                        same_thread: true,
                        subject_b: String::new(),
                        body_b: String::new(),
                        send_if: String::new(),
                        kind: kind.into(),
                    },
                )
                .unwrap();
        }

        /// The person's open tasks: (title, which recipient).
        fn tasks(&self) -> Vec<(String, Option<i64>)> {
            self.store.tasks(self.user, false, 50).unwrap().into_iter().map(|task| (task.title, task.prospect_id)).collect()
        }

        /// A recipient with a checked address: they can be written to.
        fn lead(&self, domain: &str, email: &str, name: &str) -> i64 {
            let lead = Lead { domain: domain.into(), email: email.into(), name: name.into(), ..Default::default() };
            let id = match self.store.add_prospect(&self.campaign(), &lead).unwrap() {
                Added::New(id) | Added::Updated(id) | Added::Same(id) => id,
                Added::Stopped => panic!("the address is on the stop list"),
            };
            self.store.mark_checked(id).unwrap();
            id
        }

        fn prospect(&self, id: i64) -> Prospect {
            self.store.prospect(id).unwrap().unwrap()
        }

        fn events(&self, id: i64) -> Vec<String> {
            let mut all = self.store.events_of(&[id], 50).unwrap();
            all.remove(&id).unwrap_or_default().into_iter().map(|e| e.kind).collect()
        }

        /// Emails in the send queue: (to, subject, the email itself).
        fn queue(&self) -> Vec<(String, String, String)> {
            self.store
                .list_outbox(self.user)
                .unwrap()
                .into_iter()
                .map(|mail| (mail.recipients.join(","), mail.subject, String::from_utf8_lossy(&mail.raw).into_owned()))
                .collect()
        }

        /// Time has come: all the next-email due times are in the past.
        fn days_pass(&self) {
            self.store.with_conn(|conn| Ok(conn.execute("UPDATE prospects SET next_at = 1 WHERE next_at IS NOT NULL", [])?)).unwrap();
        }

        /// Processes mail that arrived by this second of the stand's clock.
        fn catch(&self) -> Result<(Caught, Vec<Stopped>)> {
            catch_mail_until(&self.store, self.clock.get())
        }

        /// An email without a body, for counting: foreign, nobody's.
        fn filler(&self, at: i64) -> i64 {
            let uid = self.uid.get() + 1;
            self.uid.set(uid);
            let id = self
                .store
                .upsert_message(&NewMessage {
                    account_id: self.account,
                    folder_id: self.inbox,
                    uid,
                    subject: format!("email {uid}"),
                    from_addr: "someone@else.test".into(),
                    received_at: Utc::now().timestamp(),
                    ..NewMessage::default()
                })
                .unwrap();
            self.store
                .with_conn(|conn| Ok(conn.execute("UPDATE messages SET indexed_at = ?1 WHERE id = ?2", rusqlite::params![at, id])?))
                .unwrap();
            id
        }

        /// Puts an incoming email, raw, as the server would bring it.
        fn incoming(&self, raw: &str) -> i64 {
            let uid = self.uid.get() + 1;
            self.uid.set(uid);
            let headers = crate::imap::sync::unfolded_headers(raw.as_bytes());
            let header = |name: &str| {
                headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string())
            };
            let bare = |value: String| value.trim().trim_matches(['<', '>']).to_string();
            let from = header("From").unwrap_or_default();
            let from_addr = from.rsplit_once('<').map(|(_, addr)| addr.trim_matches('>').to_string()).unwrap_or(from);

            let id = self
                .store
                .upsert_message(&NewMessage {
                    account_id: self.account,
                    folder_id: self.inbox,
                    uid,
                    message_id: header("Message-ID").map(bare),
                    in_reply_to: header("In-Reply-To").map(bare),
                    refs: header("References").map(|refs| refs.split_whitespace().map(|r| bare(r.to_string())).collect::<Vec<_>>().join(" ")),
                    subject: header("Subject").unwrap_or_default(),
                    from_addr: from_addr.to_lowercase(),
                    received_at: Utc::now().timestamp(),
                    ..NewMessage::default()
                })
                .unwrap();
            let path = self.bodies.0.join(format!("{uid}.eml"));
            std::fs::write(&path, raw.replace('\n', "\r\n")).unwrap();
            self.store.set_body_path(id, &path.to_string_lossy()).unwrap();
            // The email landed in the index in the next second of the stand's clock.
            let at = self.clock.get() + 1;
            self.clock.set(at);
            self.store
                .with_conn(|conn| Ok(conn.execute("UPDATE messages SET indexed_at = ?1 WHERE id = ?2", rusqlite::params![at, id])?))
                .unwrap();
            id
        }

        /// The `Message-ID` of the last email sent to the recipient.
        fn last_id(&self, prospect: i64) -> String {
            self.store.sends_of(prospect).unwrap().last().unwrap().message_id.clone()
        }
    }

    fn man(id: i64, name: &str, vars: &str) -> Prospect {
        Prospect {
            id,
            campaign_id: 1,
            domain: "blog.test".into(),
            email: "olga@blog.test".into(),
            name: name.into(),
            vars: vars.into(),
            status: "ready".into(),
            step_done: 0,
            next_at: None,
            placement_url: String::new(),
            link_ok: false,
            link_rel: String::new(),
            link_anchor: String::new(),
            link_checked_at: None,
            price: String::new(),
            note: String::new(),
            why: String::new(),
            checked_at: None,
            opener: String::new(),
            opener_at: None,
            reply_kind: String::new(),
            reply_brief: String::new(),
            reply_id: None,
            reply_at: None,
            stage: 0,
            stage_at: None,
            value: 0,
            closed_at: None,
            company: String::new(),
        }
    }

    fn text(template: &str, prospect: &Prospect, campaign: &Campaign, link: &str) -> (String, Vec<String>) {
        let mut missing = Vec::new();
        let out = render(template, &Fill { prospect, campaign, unsubscribe: link, meeting: "https://m.test/meet/intro?p=t1" }, &mut missing);
        (out, missing)
    }

    // ── Putting the email together ───────────────────────────────────────

    #[test]
    fn variables_fill_in_and_missing_ones_are_named() {
        let stand = stand("links");
        let campaign = stand.campaign();
        let olga = man(4, "Olga Smith", r#"{"Company": "Daisy", "city": ""}"#);

        let (out, missing) = text("{{name}} from {{company}}, {{domain}} → {{target}}", &olga, &campaign, "");
        assert_eq!(out, "Olga Smith from Daisy, blog.test → https://fornax.test/vin");
        assert!(missing.is_empty());

        // A spreadsheet field name is written however: case does not matter.
        assert_eq!(text("{{COMPANY}} / {{first_name}}", &olga, &campaign, "").0, "Daisy / Olga");

        // No value and no fallback word: the email will not go out, and it says
        // why: an empty field and a field that does not exist at all.
        let (_, missing) = text("{{city}} and {{position}}, again {{city}}", &olga, &campaign, "");
        assert_eq!(missing, vec!["city", "position"]);

        // A fallback word covers the gap.
        let nobody = man(4, "", "{}");
        let (out, missing) = text("Hello, {{name|there}}!", &nobody, &campaign, "");
        assert_eq!((out.as_str(), missing.is_empty()), ("Hello, there!", true));
    }

    #[test]
    fn optional_variable_leaves_no_hole() {
        let stand = stand("links");
        let campaign = stand.campaign();
        let olga = man(4, "Olga", "{}");

        // There is no opening line: the paragraph for it collapses, and this is not
        // counted as a gap.
        let (out, missing) = text("Hello!\n\n{{opener}}\n\nWriting on business.\n\n{{unsubscribe}}", &olga, &campaign, "");
        assert_eq!(out, "Hello!\n\nWriting on business.");
        assert!(missing.is_empty());

        let mut warm = olga.clone();
        warm.opener = "Read your piece on engine oils.".into();
        let (out, _) = text("{{opener}}\n\nWriting on business.\nUnsubscribe: {{unsubscribe}}", &warm, &campaign, "https://m.test/u/abc");
        assert_eq!(out, "Read your piece on engine oils.\n\nWriting on business.\nUnsubscribe: https://m.test/u/abc");
    }

    #[test]
    fn phrase_variants_are_chosen_consistently_and_never_come_from_data() {
        let stand = stand("links");
        let campaign = stand.campaign();
        let olga = man(4, "Olga", r#"{"trick": "{one|two}"}"#);

        let template = "{Hi|Hello|Good day}, {{name}}. {I am writing|I am reaching out} on business.";
        let (first, _) = text(template, &olga, &campaign, "");
        // An email assembled twice is the same email.
        assert_eq!(first, text(template, &olga, &campaign, "").0);
        assert!(!first.contains('{') && !first.contains('|'), "{first}");
        // Another recipient gets other words, at least someone out of ten.
        assert!((5..15).any(|id| text(template, &man(id, "Olga", "{}"), &campaign, "").0 != first));

        // Braces in a value from someone else's spreadsheet do not control the email.
        assert_eq!(text("Word: {{trick}}", &olga, &campaign, "").0, "Word: {one|two}");
        // A variable with a fallback word inside a variant is not an extra bar.
        let (out, _) = text("{Hello, {{position|colleague}}|Hello, {{position|colleague}}}!", &olga, &campaign, "");
        assert_eq!(out, "Hello, colleague!");
        // Single braces without a bar are just text.
        assert_eq!(text("Code {abc} and {", &olga, &campaign, "").0, "Code {abc} and {");
    }

    #[test]
    fn required_variable_list_matches_substitution() {
        let stand = stand("links");
        let campaign = stand.campaign();
        let folk = [
            man(4, "Olga Smith", r#"{"Company": "Daisy", "city": "", "state": 12, "empty": null}"#),
            man(5, "", "{}"),
            man(6, "Petr", r#"{"city": "Springfield", "": "nameless"}"#),
        ];
        // Without phrase variants: everything a person can type in an email,
        // crooked things included: the list must name exactly what
        // substitution would, and in the same order. Russian aliases count too.
        let plain = [
            "Hello, {{name}}! Writing about {{domain}} from {{city}}.",
            "{{ name }} and {{Name}}, {{NAME|colleague}}, again {{name}}",
            "{{company}} / {{COMPANY}} / {{state}} / {{empty}} / {{position}}",
            "{{отписка}} {{заход}} {{встреча}} {{ссылка}} {{first_name}} {{email}}",
            "{{}} and {{ }} and {{|spare}} and {{name|}}",
            "unclosed {{name and further {{city}} text",
            "closed {{city}} and unclosed {{position",
            "{{{name}}} and }} extra {{city}}",
            "no variables at all",
            "",
        ];
        for template in plain {
            let names = hard_names(template).unwrap_or_else(|| panic!("'{template}' has no variants"));
            for prospect in &folk {
                let fill = Fill { prospect, campaign: &campaign, unsubscribe: "", meeting: "-" };
                let fields = prospect.fields();
                let fast: Vec<String> = names.iter().filter(|name| !has_value(name, &fill, &fields)).cloned().collect();
                let mut missing = Vec::new();
                let out = render(template, &fill, &mut missing);
                assert_eq!(fast, missing, "'{template}' for prospect {}", prospect.id);
                // And the text itself does not depend on the recipient's id: there is nothing to expand.
                let other = Prospect { id: prospect.id + 7, ..prospect.clone() };
                assert_eq!(out, render(template, &Fill { prospect: &other, ..fill }, &mut Vec::new()), "«{template}»");
            }
        }
        // With phrase variants there is no list: what gets into the email is decided by expansion.
        for template in ["{Hi|Hello}, {{name}}", "{Hello, {{name}}|Good day}", "Code {abc} and {{name}}", "{{name}} and {"] {
            assert_eq!(hard_names(template), None, "«{template}»");
        }
    }

    #[test]
    fn email_is_assembled_with_signature_footer_and_reply_subject() {
        let stand = stand("links");
        let mut campaign = stand.campaign();
        campaign.signature = true;
        let steps = stand.store.campaign_steps(stand.campaign).unwrap();
        let olga = man(4, "Olga", "{}");

        let first = compose(&campaign, &steps, &steps[0], &olga, "Sales team\nfornax.test", "https://m.test/u/t1", "", None);
        assert_eq!(first.subject, "Question about blog.test");
        assert_eq!(
            first.body,
            "Hello, Olga!\n\nWriting about blog.test.\n\n-- \nSales team\nfornax.test\n\nUnsubscribe: https://m.test/u/t1"
        );
        assert!(first.missing.is_empty());

        // A reminder without its own subject continues the subject of the first email, the one
        // it actually went out with.
        let second = compose(&campaign, &steps, &steps[1], &olga, "", "", "", Some("Question about blog.test"));
        assert_eq!(second.subject, "Re: Question about blog.test");
        // Without an unsubscribe link and a signature there is no tail, and no blank line for it either.
        assert_eq!(second.body, "A reminder about my email.\n\nUnsubscribe:");
        // "Re:" is not doubled.
        assert_eq!(compose(&campaign, &steps, &steps[1], &olga, "", "", "", Some("Re: Question")).subject, "Re: Question");
    }

    #[test]
    fn second_email_variant_goes_to_half() {
        let stand = stand("links");
        let campaign = stand.campaign();
        let mut steps = stand.store.campaign_steps(stand.campaign).unwrap();
        steps[0].subject_b = "Another subject".into();
        steps[0].body_b = "Another text.".into();

        let even = compose(&campaign, &steps, &steps[0], &man(4, "Olga", "{}"), "", "", "", None);
        let odd = compose(&campaign, &steps, &steps[0], &man(5, "Olga", "{}"), "", "", "", None);
        assert_eq!((even.variant, even.subject.as_str()), (0, "Question about blog.test"));
        assert_eq!((odd.variant, odd.subject.as_str()), (1, "Another subject"));
        assert!(odd.body.starts_with("Another text."));

        // No second variant: everyone gets the first.
        steps[0].body_b.clear();
        assert_eq!(compose(&campaign, &steps, &steps[0], &man(5, "Olga", "{}"), "", "", "", None).variant, 0);
    }

    // ── When to write ────────────────────────────────────────────────────

    #[test]
    fn sending_hours_are_counted_in_the_recipient_zone() {
        let stand = stand("links");
        let mut campaign = stand.campaign();
        campaign.send_from_hour = 9;
        campaign.send_to_hour = 18;
        campaign.skip_weekend = true;

        // Wednesday, 15:00 GMT: in Moscow 18:00, too late; in New York
        // 11:00, just the time.
        let wednesday = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 10, 7, 15, 0, 0).unwrap();
        assert!(!time_allows(&campaign, crate::when::parse_zone("Europe/Moscow"), wednesday));
        assert!(time_allows(&campaign, crate::when::parse_zone("America/New_York"), wednesday));

        // Saturday: we do not write; but where it is still Friday, we do.
        let saturday = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 10, 10, 0, 0, 0).unwrap();
        assert!(!time_allows(&campaign, crate::when::parse_zone("Asia/Tokyo"), saturday));
        assert!(time_allows(&campaign, crate::when::parse_zone("America/Los_Angeles"), saturday));

        // The recipient's own zone outranks the campaign's zone.
        campaign.timezone = "Europe/Moscow".into();
        let far = man(4, "Olga", r#"{"Timezone": "America/New_York"}"#);
        assert_eq!(zone_of(&campaign, &far), crate::when::parse_zone("America/New_York"));
        assert_eq!(zone_of(&campaign, &man(4, "Olga", "{}")), crate::when::parse_zone("Europe/Moscow"));
        // Garbage instead of a zone is the same as none of its own.
        assert_eq!(zone_of(&campaign, &man(4, "Olga", r#"{"tz": "somewhere"}"#)), crate::when::parse_zone("Europe/Moscow"));
        // A zone can also be named by an offset: "MSK+4" is UTC+7.
        assert_eq!(zone_of(&campaign, &man(4, "Olga", r#"{"Time zone": "MSK+4"}"#)), crate::when::parse_zone("Etc/GMT-7"));

        // By city, country and phone the zone is guessed only when the campaign asks for it.
        let far = man(4, "Olga", r#"{"City": "Vladivostok"}"#);
        assert_eq!((campaign.local_time, zone_of(&campaign, &far)), (false, crate::when::parse_zone("Europe/Moscow")));
        campaign.local_time = true;
        assert_eq!(own_zone(&campaign, &far), Some((crate::when::parse_zone("Asia/Vladivostok").unwrap(), crate::zones::Source::City)));
        assert_eq!(zone_of(&campaign, &man(4, "Olga", r#"{"phone": "+49 30 000000"}"#)), crate::when::parse_zone("Europe/Berlin"));
        // Nothing is known: the campaign's hours, as before.
        assert_eq!((own_zone(&campaign, &man(4, "Olga", "{}")), zone_of(&campaign, &man(4, "Olga", "{}"))), (None, crate::when::parse_zone("Europe/Moscow")));
        // At nine in the morning in Vladivostok Moscow is still asleep, but the email can already go.
        let early = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 10, 6, 23, 30, 0).unwrap();
        assert!(time_allows(&campaign, zone_of(&campaign, &far), early) && !time_allows(&campaign, zone_of(&campaign, &man(4, "Olga", "{}")), early));
    }

    /// A new campaign writes by the recipient's hours at once; older ones have this off.
    #[test]
    fn new_campaign_learns_the_recipient_zone_itself() {
        let stand = stand("plain");
        let fresh = stand.store.create_campaign(stand.user, "Fresh", "", "plain", "en", "", "").unwrap();
        assert!(stand.store.campaign(fresh).unwrap().unwrap().local_time);
        // The "Sending" form with the box unticked turns it off, like any checkbox.
        assert!(!stand.campaign().local_time);
    }

    /// Without the cold module a campaign writes from one mailbox; the gradual start and
    /// the opening line stay; its own settings stay as they were.
    #[test]
    fn without_the_cold_module_a_campaign_runs_warm() {
        let stand = stand("plain");
        let mut campaign = stand.campaign();
        campaign.from_accounts = vec![stand.account, stand.account + 1];
        campaign.ramp = 10;
        campaign.ai_opener = true;
        let warm = warm_only(&campaign, false);
        assert_eq!((warm.from_accounts.clone(), warm.ramp, warm.ai_opener), (vec![stand.account], 10, true));
        assert_eq!(warm_only(&campaign, true).from_accounts.len(), 2, "a contract license keeps everything");
        assert!(!crate::license::cold(&stand.store), "no license: the cold module is off");
    }

    #[test]
    fn ramp_up_raises_the_daily_limit_gradually() {
        let stand = stand("links");
        let mut campaign = stand.campaign();
        campaign.daily_limit = 50;
        campaign.ramp = 10;
        campaign.started_at = Some(1_000_000);

        assert_eq!(allowance(&campaign, 1_000_000), 10);
        assert_eq!(allowance(&campaign, 1_000_000 + 86_400 * 2 + 5), 30);
        // Ramp-up does not go above the daily limit.
        assert_eq!(allowance(&campaign, 1_000_000 + 86_400 * 30), 50);
        // Without ramp-up, the limit at once.
        campaign.ramp = 0;
        assert_eq!(allowance(&campaign, 1_000_000), 50);
    }

    // ── Recipient list ───────────────────────────────────────────────────

    #[test]
    fn list_of_lines_is_parsed_in_any_order() {
        let (leads, skipped) = read_leads(
            "seo-blog.ru\n\
             marketing.example.com editor@marketing.example.com Olga S.\n\
             Ivan Petrov <ivan@firm.com>\n\
             OLGA@Partner.Test\n\
             just words\n",
        );
        assert_eq!(skipped, 1);
        let got: Vec<(&str, &str, &str)> =
            leads.iter().map(|l| (l.domain.as_str(), l.email.as_str(), l.name.as_str())).collect();
        assert_eq!(
            got,
            vec![
                ("seo-blog.ru", "", ""),
                ("marketing.example.com", "editor@marketing.example.com", "Olga S."),
                ("", "ivan@firm.com", "Ivan Petrov"),
                ("", "olga@partner.test", ""),
            ]
        );
    }

    #[test]
    fn table_with_a_header_gives_own_fields() {
        // As from Excel: semicolons, quotes, a semicolon and a line break inside a field.
        let (leads, skipped) = read_leads(
            "\u{feff}Email;Name;Company;City;Website\r\n\
             ivan@firm.com;Ivan;\"Daisy \"\"Ltd\"\"; wholesale\";Springfield;firm.com\r\n\
             ;No address;Empty;;\r\n\
             olga@gmail.com;\"Olga\nSmith\";;Boston;\r\n",
        );
        assert_eq!(skipped, 1);
        assert_eq!(leads.len(), 2);
        assert_eq!((leads[0].email.as_str(), leads[0].name.as_str(), leads[0].domain.as_str()), ("ivan@firm.com", "Ivan", "firm.com"));
        assert_eq!(leads[0].vars["Company"], "Daisy \"Ltd\"; wholesale");
        assert_eq!(leads[0].vars["City"], "Springfield");
        // An empty cell does not become a field.
        assert!(!leads[1].vars.contains_key("Company"));
        assert_eq!(leads[1].name, "Olga\nSmith");

        // Copied from a spreadsheet: tab-separated; first and last name apart.
        let (leads, _) = read_leads("first name\tlast name\temail\ttimezone\nJohn\tSmith\tjohn@acme.com\tAmerica/Chicago\n");
        assert_eq!((leads[0].name.as_str(), leads[0].email.as_str()), ("John Smith", "john@acme.com"));
        assert_eq!(leads[0].vars["timezone"], "America/Chicago");

        // Commas in a line without a header are not a table, just separators.
        let (leads, skipped) = read_leads("blog.ru, editor@blog.ru, Olga");
        assert_eq!((leads.len(), skipped), (1, 0));
        assert_eq!((leads[0].domain.as_str(), leads[0].email.as_str(), leads[0].name.as_str()), ("blog.ru", "editor@blog.ru", "Olga"));
    }

    #[test]
    fn own_fields_are_edited_as_text_and_read_back() {
        let fields = read_fields("company: Daisy\ncity :  Springfield \nno value:\nline without a colon\nsite: https://firm.com");
        assert_eq!(fields.len(), 3);
        assert_eq!(fields["site"], "https://firm.com");
        assert_eq!(fields_text(&fields), "city: Springfield\ncompany: Daisy\nsite: https://firm.com");
        assert_eq!(read_fields(&fields_text(&fields)), fields);
    }

    // ── Campaign pass ────────────────────────────────────────────────────

    #[tokio::test]
    async fn sequence_goes_email_by_email_in_one_thread() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");

        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 1);
        let queue = stand.queue();
        assert_eq!(queue.len(), 1);
        let (to, subject, raw) = &queue[0];
        assert_eq!((to.as_str(), subject.as_str()), ("olga@blog.test", "Question about blog.test"));

        // The email has one-click unsubscribe headers, and the link in them is the same
        // as in the text.
        let headers = crate::imap::sync::unfolded_headers(raw.as_bytes());
        let header = |name: &str| headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()).unwrap_or_default();
        let link = header("List-Unsubscribe").trim_matches(['<', '>']).to_string();
        assert!(link.starts_with("https://mailrust.com/u/") && link.len() == "https://mailrust.com/u/".len() + 32, "{link}");
        assert_eq!(header("List-Unsubscribe-Post"), "List-Unsubscribe=One-Click");
        let body = crate::mailview::plain_text(raw.as_bytes());
        assert!(body.contains(&format!("Unsubscribe: {link}")), "{body}");
        let token = link.rsplit('/').next().unwrap();
        assert_eq!(stand.store.send_by_token(token).unwrap().unwrap().prospect_id, olga);

        let now = stand.prospect(olga);
        assert_eq!((now.status.as_str(), now.step_done), ("writing", 1));
        assert!(now.next_at.unwrap() > Utc::now().timestamp() + 3 * 86400);

        // The reminder is not due yet, so the second pass sends nothing.
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);

        // Now it is due: the reminder goes as a reply to the first email, from the same
        // mailbox and with an "Re:" subject.
        stand.days_pass();
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 1);
        let (_, subject, raw) = &stand.queue()[1];
        assert_eq!(subject, "Re: Question about blog.test");
        let first = stand.store.sends_of(olga).unwrap()[0].message_id.clone();
        let headers = crate::imap::sync::unfolded_headers(raw.as_bytes());
        let header = |name: &str| headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()).unwrap_or_default();
        assert_eq!(header("In-Reply-To"), format!("<{first}>"));
        assert_eq!(header("References"), format!("<{first}>"));
        assert!(header("From").contains("derek@fornax.test"));

        // The last email went out just now: it is too early to say "no reply":
        // the recipient stays in the sequence for another week.
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);
        let waits = stand.prospect(olga);
        assert_eq!((waits.status.as_str(), waits.step_done), ("writing", 2));
        assert!(waits.next_at.unwrap() > Utc::now().timestamp() + 6 * 86400);

        // A week has passed with no reply: the conversation ends in silence. The third
        // email in the sequence exists but is empty: an empty email does not go out.
        assert_eq!(stand.store.campaign_steps(stand.campaign).unwrap().len(), 3);
        stand.days_pass();
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);
        assert_eq!(stand.queue().len(), 2);
        let end = stand.prospect(olga);
        assert_eq!((end.status.as_str(), end.why.as_str()), ("lost", "silent"));
        assert_eq!(stand.events(olga), vec!["ended", "sent", "sent"]);
    }

    #[tokio::test]
    async fn without_data_the_email_does_not_go_and_the_queue_moves_on() {
        let stand = stand("plain");
        stand.step(1, "Question", "Hello, {{name}}! Are you from {{company}}?", true);
        let nameless = stand.lead("", "anon@firm.test", "");
        let full = match stand
            .store
            .add_prospect(
                &stand.campaign(),
                &Lead {
                    email: "vera@firm.test".into(),
                    name: "Vera".into(),
                    vars: read_fields("company: Daisy"),
                    ..Default::default()
                },
            )
            .unwrap()
        {
            Added::New(id) => id,
            other => panic!("{other:?}"),
        };
        stand.store.mark_checked(full).unwrap();

        // The first in the queue has no name: they are put on hold, and the email goes to the second.
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 1);
        let held = stand.prospect(nameless);
        assert_eq!((held.status.as_str(), held.why.as_str(), held.step_done), ("hold", "gap", 0));
        assert_eq!(stand.events(nameless), vec!["gap"]);
        let queue = stand.queue();
        assert_eq!(queue.len(), 1);
        assert!(crate::mailview::plain_text(queue[0].2.as_bytes()).starts_with("Hello, Vera! Are you from Daisy?"));

        // In a simple campaign there can be any number of recipients on one domain.
        assert_ne!(nameless, full);
        assert_eq!(stand.prospect(full).domain, "firm.test");
    }

    #[tokio::test]
    async fn stop_list_and_limits_stop_emails() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        let vera = stand.lead("seo.test", "vera@seo.test", "Vera");
        let ira = stand.lead("news.test", "ira@news.test", "Ira");

        // The address got on the stop list after the check: there will be no email.
        stand.store.suppress(stand.user, "olga@blog.test", "manual", "").unwrap();
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 1);
        let stopped = stand.prospect(olga);
        assert_eq!((stopped.status.as_str(), stopped.why.as_str()), ("lost", "suppressed"));
        assert_eq!(stand.queue()[0].0, "vera@seo.test");

        // The pause between emails: until it is over, the next one does not go.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET pace_seconds = 600", [])?)).unwrap();
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 901", [])?)).unwrap();
        // The mailbox's daily limit is used up: no email either.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET per_account_limit = 1", [])?)).unwrap();
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET per_account_limit = 50", [])?)).unwrap();
        // A stopped campaign is silent.
        stand.store.set_campaign_status(stand.user, stand.campaign, "paused").unwrap();
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);
        stand.store.set_campaign_status(stand.user, stand.campaign, "running").unwrap();

        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 1);
        assert_eq!(stand.prospect(ira).step_done, 1);
        let _ = vera;
    }

    // ── What came back ───────────────────────────────────────────────────

    #[tokio::test]
    async fn reply_is_found_by_thread_even_from_another_address() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let ours = stand.last_id(olga);

        // Not Olga but her colleague replies, in the same thread.
        let reply = stand.incoming(&format!(
            "From: Petr <petr@blog-holding.test>\nTo: derek@fornax.test\nSubject: Re: Question about blog.test\n\
             Message-ID: <r1@blog-holding.test>\nIn-Reply-To: <{ours}>\nReferences: <{ours}>\n\nYes, interesting. Send the terms.\n"
        ));
        let (caught, halted) = stand.catch().unwrap();
        assert_eq!((caught.replies, caught.autos, caught.bounces, halted.len()), (1, 0, 0, 0));

        let now = stand.prospect(olga);
        assert_eq!((now.status.as_str(), now.reply_id, now.next_at), ("replied", Some(reply), None));
        // The log shows which address replied.
        let journal = stand.store.events_of(&[olga], 5).unwrap().remove(&olga).unwrap();
        assert_eq!((journal[0].kind.as_str(), journal[0].detail.as_str()), ("replied", "petr@blog-holding.test"));

        // The sequence is stopped: the delay has passed, but the reminder does not go.
        stand.days_pass();
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);
        // The email is processed once: a repeated pass does not touch it.
        assert_eq!(stand.catch().unwrap().0, Caught::default());
    }

    /// A sequence branch: those who opened the email get one continuation, those who did not
    /// get another, at the same time. Whoever an email does not fit
    /// skips it and goes straight to the next one.
    #[tokio::test]
    async fn sequence_branch_gives_each_their_own_email() {
        let stand = stand("plain");
        stand.branch(2, 4, "opened", "I see you opened my email. What do you think?");
        stand.branch(3, 4, "not_opened", "My email may have got lost, so here is a reminder.");
        let reader = stand.lead("", "reader@a.test", "Reader");
        let sleeper = stand.lead("", "sleeper@b.test", "Sleeper");
        assert_eq!(drain(&stand).await, 2);

        // The reader opened the email; five days have passed since.
        let days_ago = |days: i64| {
            stand
                .store
                .with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - ?1, sent_at = queued_at - ?1", [days * 86_400])?))
                .unwrap();
            stand.days_pass();
        };
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET opened_at = 1 WHERE prospect_id = ?1", [reader])?)).unwrap();
        days_ago(5);
        // Both emails go out in this same pass: a skip does not postpone the next one.
        assert_eq!(drain(&stand).await, 2);

        let letters = |id: i64| stand.store.sends_of(id).unwrap().iter().map(|send| send.step).collect::<Vec<_>>();
        // The one who opened got "what do you think"; the one who did not skipped it and got their own the same day.
        assert_eq!((letters(reader), letters(sleeper)), (vec![1, 2], vec![1, 3]));
        assert!(stand.events(sleeper).contains(&"skipped".to_string()) && !stand.events(reader).contains(&"skipped".to_string()));
        let bodies: Vec<String> = stand.queue().iter().map(|(to, _, raw)| format!("{to}: {}", crate::mailview::plain_text(raw.as_bytes()))).collect();
        assert!(bodies.iter().any(|text| text.starts_with("reader@a.test: I see you opened my email")), "{bodies:?}");
        assert!(bodies.iter().any(|text| text.starts_with("sleeper@b.test: My email may have got lost")), "{bodies:?}");

        // The next email's due time: the one who opened skips the "reminder to non-openers", and
        // the sequence ends for them in silence, like for anyone with nothing more to receive.
        days_ago(5);
        drain(&stand).await;
        assert_eq!((letters(reader), stand.prospect(reader).step_done), (vec![1, 2], 3));
        days_ago(8);
        drain(&stand).await;
        drain(&stand).await;
        assert_eq!((stand.prospect(reader).status.as_str(), stand.prospect(reader).why.as_str()), ("lost", "silent"));
        assert_eq!((stand.prospect(sleeper).status.as_str(), letters(sleeper)), ("lost", vec![1, 3]));

        // The condition knows no opens if the campaign did not count them: "did not open" holds for everyone.
        assert!(crate::store::outreach::step_applies("not_opened", false, false) && !crate::store::outreach::step_applies("opened", false, false));
    }

    /// The "pick a time" link: it goes into the email with its own token, by which
    /// the booking recognises the recipient. A booking is a reply: the sequence stops,
    /// and on the funnel they are at the meeting stage.
    #[tokio::test]
    async fn booking_link_is_in_the_email_and_a_booking_is_a_reply() {
        let stand = stand("plain");
        stand.step(1, "Shall we talk?", "Hello, {{name}}! Pick a time: {{meeting}}", true);
        let olga = stand.lead("", "olga@blog.test", "Olga");

        // The campaign has no booking page: the email does not go, there is nowhere to invite to.
        assert_eq!(drain(&stand).await, 0);
        let held = stand.prospect(olga);
        assert_eq!((held.status.as_str(), held.why.as_str()), ("hold", "gap"));
        assert!(uses_meeting(&stand.store.campaign_steps(stand.campaign).unwrap()[0]));

        // A page is named: the link goes into the email, with this email's token.
        let page = stand
            .store
            .save_booking_page(
                stand.user,
                0,
                &crate::store::booking::PageEdit {
                    title: "Intro".into(),
                    slug: "intro".into(),
                    minutes: 30,
                    account_id: stand.account,
                    days: vec![1, 2, 3, 4, 5],
                    from_hour: 10,
                    to_hour: 18,
                    horizon_days: 14,
                    active: true,
                    ..Default::default()
                },
                "ru",
            )
            .unwrap();
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET booking_page = ?1, stages = ?2", rusqlite::params![page, r#"["Interest","Meeting","Deal"]"#])?)).unwrap();
        assert_eq!(stand.campaign().booking_slug, "intro");
        stand.store.resume_prospect(olga, None).unwrap();
        assert_eq!(drain(&stand).await, 1);
        let send = stand.store.sends_of(olga).unwrap().pop().unwrap();
        let token: String = stand.store.with_conn(|conn| Ok(conn.query_row("SELECT token FROM campaign_sends WHERE id = ?1", [send.id], |row| row.get(0))?)).unwrap();
        let body = crate::mailview::plain_text(stand.queue()[0].2.as_bytes());
        assert!(body.contains(&format!("Pick a time: {}/meet/intro?p={token}", public_base())), "{body}");

        // Booking was closed: there is no link again, and the campaign sees it.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE booking_pages SET active = 0", [])?)).unwrap();
        assert_eq!(meeting_url(&stand.campaign(), "t"), "");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE booking_pages SET active = 1", [])?)).unwrap();

        // Booked: they replied, moved to the "Meeting" stage, and the log says for when.
        let at = Utc::now().timestamp() + 86_400;
        booked(&stand.store, &stand.prospect(olga), at).unwrap();
        let now = stand.prospect(olga);
        assert_eq!((now.status.as_str(), now.stage, now.next_at, now.reply_id), ("replied", 2, None, None));
        let journal = stand.store.events_of(&[olga], 5).unwrap().remove(&olga).unwrap();
        assert_eq!((journal[0].kind.as_str(), journal[0].detail.as_str()), ("booked", at.to_string().as_str()));
        // No more reminders go to them.
        stand.days_pass();
        assert_eq!(drain(&stand).await, 0);
        // A booking by someone who already replied but stands before the meeting also moves them to the meeting stage.
        stand.store.set_prospect_stage(olga, 1).unwrap();
        booked(&stand.store, &stand.prospect(olga), at + 3600).unwrap();
        assert_eq!(stand.prospect(olga).stage, 2);
    }

    /// Frequency cap: a person who was written to by another campaign a few days ago,
    /// or got a newsletter, has the email wait; the own sequence goes by its own delays.
    #[tokio::test]
    async fn frequency_cap_holds_the_email_while_the_person_was_written_to_recently() {
        let stand = stand("plain");
        let olga = stand.lead("", "olga@blog.test", "Olga");
        let petr = stand.lead("", "petr@shop.test", "Petr");
        stand.store.set_contact_gap(stand.user, 7).unwrap();
        assert_eq!(stand.store.contact_gap(stand.user), 7);

        // Another campaign wrote to Olga three days ago; nobody wrote to Petr.
        let other = stand.store.create_campaign(stand.user, "Another", "", "plain", "en", "", "").unwrap();
        let ago = Utc::now().timestamp() - 3 * 86_400;
        stand.store.with_conn(|conn| {
            Ok(conn.execute(
                "INSERT INTO campaign_sends (user_id, campaign_id, prospect_id, step, variant, account_id, to_addr, subject, message_id, token, queued_at, sent_at)
                 VALUES (?1, ?2, 0, 1, 0, ?3, 'olga@blog.test', 'Other', 'x@y', 'tok-cap', ?4, ?4)",
                rusqlite::params![stand.user, other, stand.account, ago],
            )?)
        }).unwrap();

        assert_eq!(drain(&stand).await, 1);
        assert_eq!(stand.queue()[0].0, "petr@shop.test");
        // Olga waits: her email is due in four days, and the log says why.
        let waits = stand.prospect(olga);
        assert_eq!((waits.status.as_str(), waits.step_done), ("ready", 0));
        assert!((waits.next_at.unwrap() - (ago + 7 * 86_400)).abs() < 5);
        assert_eq!(stand.events(olga).first().map(String::as_str), Some("capped"));
        // Until the time is up, this is not written to the log a second time.
        assert_eq!(drain(&stand).await, 0);
        assert_eq!(stand.events(olga).iter().filter(|kind| *kind == "capped").count(), 1);

        // The cap does not hold back Petr's own reminder: the sequence has its own delays.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE prospects SET next_at = 1 WHERE id = ?1", [petr])?)).unwrap();
        assert_eq!(drain(&stand).await, 1);
        assert_eq!(stand.prospect(petr).step_done, 2);

        // A newsletter issue also counts as "written recently"; someone else's newsletter and an email that did not go out do not.
        let stranger = stand.store.create_user("other", "long-enough-pass", Role::User).unwrap();
        stand.store.with_conn(|conn| {
            conn.execute_batch(&format!(
                "INSERT INTO lists (id, user_id, name, key, created_at) VALUES (71, {me}, 'News', 'k71', 1), (72, {stranger}, 'Others', 'k72', 1);
                 INSERT INTO issues (id, list_id, created_at) VALUES (81, 71, 1), (82, 72, 1);
                 INSERT INTO subscribers (id, list_id, email, token, created_at) VALUES (91, 71, 'ira@news.test', 't91', 1), (92, 72, 'vera@seo.test', 't92', 1), (93, 71, 'zoya@x.test', 't93', 1);
                 INSERT INTO deliveries (issue_id, subscriber_id, token, to_addr, queued_at, sent_at) VALUES (81, 91, 'd1', 'ira@news.test', {at}, {at}), (82, 92, 'd2', 'vera@seo.test', {at}, {at});
                 INSERT INTO deliveries (issue_id, subscriber_id, token, to_addr, queued_at, failed) VALUES (81, 93, 'd3', 'zoya@x.test', {at}, 'not sent');",
                me = stand.user,
                at = ago
            ))?;
            Ok(())
        }).unwrap();
        let last = |email: &str| stand.store.last_contact(stand.user, email, stand.campaign).unwrap();
        assert_eq!((last("IRA@news.test"), last("vera@seo.test"), last("zoya@x.test"), last("")), (Some(ago), None, None, None));
        // The own campaign is not "another" to itself.
        assert_eq!(stand.store.last_contact(stand.user, "olga@blog.test", other).unwrap(), None);

        // Time is up: the email to Olga goes. The cap is removed: nobody holds anybody.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 5 * 86400 WHERE token = 'tok-cap'", [])?)).unwrap();
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE prospects SET next_at = 1 WHERE id = ?1", [olga])?)).unwrap();
        assert_eq!(drain(&stand).await, 1);
        assert_eq!(stand.prospect(olga).step_done, 1);
        stand.store.set_contact_gap(stand.user, 0).unwrap();
        assert_eq!((stand.store.contact_gap(stand.user), stand.store.user_setting(stand.user, crate::store::outreach::GAP_KEY).unwrap()), (0, None));
    }

    /// "Not now": someone postponed gets the come-back email when due, just one, in the
    /// same thread, and the sequence does not continue after it.
    #[tokio::test]
    async fn postponed_get_the_come_back_email_when_due_and_only_it() {
        let stand = stand("plain");
        stand.step(3, "", "The last reminder.", true);
        stand.step(0, "", "Hello, {{name}}! You asked us to come back later: is now a good time?", true);
        let olga = stand.lead("", "olga@blog.test", "Olga");
        assert_eq!(drain(&stand).await, 1);
        let first = stand.last_id(olga);

        // Not due yet: no emails, and the sequence reminder does not go to them.
        stand.store.set_prospect_later(olga, Utc::now().timestamp() + 30 * 86_400).unwrap();
        assert_eq!(drain(&stand).await, 0);
        assert_eq!(stand.prospect(olga).status, "later");

        // Due: the come-back email goes out as a reply in the same thread.
        stand.store.set_prospect_later(olga, Utc::now().timestamp() - 1).unwrap();
        assert_eq!(drain(&stand).await, 1);
        let sends = stand.store.sends_of(olga).unwrap();
        assert_eq!(sends.iter().map(|send| send.step).collect::<Vec<_>>(), vec![1, 0]);
        let (to, subject, raw) = stand
            .queue()
            .into_iter()
            .find(|(_, _, raw)| raw.contains(&format!("In-Reply-To: <{first}>")))
            .expect("the come-back email is not in the same thread");
        assert_eq!((to.as_str(), subject.as_str()), ("olga@blog.test", "Re: Question about blog.test"));
        assert!(crate::mailview::plain_text(raw.as_bytes()).starts_with("Hello, Olga!"));

        // They are in the conversation again and wait for a reply; their sequence step is the same.
        let back = stand.prospect(olga);
        assert_eq!((back.status.as_str(), back.why.as_str(), back.step_done, back.next_at.is_some()), ("writing", "comeback", 1, true));
        assert!(stand.events(olga).contains(&"comeback".to_string()));

        // No reply: the conversation ends in silence; the second and third emails
        // of the sequence never go to them.
        stand.days_pass();
        assert_eq!(drain(&stand).await, 0);
        let gone = stand.prospect(olga);
        assert_eq!((gone.status.as_str(), gone.why.as_str()), ("lost", "silent"));
        assert_eq!(stand.store.sends_of(olga).unwrap().len(), 2);

        // In the campaign report the come-back email has its own row, the last one.
        let report = stand.store.campaign_report(stand.campaign).unwrap();
        assert_eq!(report.steps.iter().map(|line| (line.step, line.sent)).collect::<Vec<_>>(), vec![(1, 1), (2, 0), (3, 0), (0, 1)]);
        assert_eq!(report.sent, 2);
    }

    /// The campaign has no come-back email: when due, the postponed one goes to "needs
    /// a decision": what to write three months later, a person knows.
    #[tokio::test]
    async fn without_a_come_back_email_the_postponed_calls_a_person_when_due() {
        let stand = stand("plain");
        let olga = stand.lead("", "olga@blog.test", "Olga");
        assert_eq!(drain(&stand).await, 1);

        // The campaign has a delay but no text: the email does not go.
        stand.step(0, "", "", true);
        stand.store.set_prospect_later(olga, Utc::now().timestamp() - 1).unwrap();
        assert_eq!(drain(&stand).await, 0);
        let due = stand.prospect(olga);
        assert_eq!((due.status.as_str(), due.why.as_str(), due.step_done), ("hold", "later_due", 1));
        assert_eq!(stand.events(olga).first().map(String::as_str), Some("later_due"));
        assert_eq!(stand.store.sends_of(olga).unwrap().len(), 1);
        // "Time to come back" is also a task: the campaign is not opened every day.
        assert_eq!(stand.tasks(), vec![("Come back to: Olga".to_string(), Some(olga))]);
        // The person decided about the recipient themselves: the task about them is removed.
        stand.store.set_prospect_state(olga, "agreed", "").unwrap();
        assert_eq!((stand.store.sweep_prospect_tasks().unwrap(), stand.tasks().len()), (1, 0));
    }

    /// A step a person does: when due there is no email, they get a task, and
    /// the recipient waits. The task is done: the sequence moves on at its time.
    #[tokio::test]
    async fn manual_step_creates_a_task_and_waits_for_a_person() {
        let stand = stand("plain");
        stand.manual(2, "call", "", "Ask whether the email about {{domain}} arrived. Name: {{name}}, position: {{position}}");
        stand.step(3, "", "The last email.", true);
        let olga = stand.lead("", "olga@blog.test", "Olga");
        assert_eq!(drain(&stand).await, 1);

        // The second step is due: the email does not go, a task for today is created.
        stand.days_pass();
        assert_eq!(drain(&stand).await, 0);
        let waiting = stand.prospect(olga);
        assert_eq!((waiting.status.as_str(), waiting.why.as_str(), waiting.step_done, waiting.next_at), ("hold", "task", 1, None));
        let tasks = stand.store.tasks(stand.user, false, 10).unwrap();
        assert_eq!(tasks.len(), 1);
        let task = &tasks[0];
        // Named by the kind of task and the recipient; leads to them; about whom and from which campaign, in a line.
        assert_eq!(
            (task.title.as_str(), task.prospect_id, task.campaign_id, task.prospect_email.as_str(), task.subject.as_str(), task.sender.as_str()),
            ("Call: Olga", Some(olga), Some(stand.campaign), "olga@blog.test", "Trial", "Olga")
        );
        // The note has substitutions; what the recipient lacks is simply absent. Below is how to reach them.
        assert_eq!(task.notes, "Ask whether the email about blog.test arrived. Name: Olga, position:\n\nolga@blog.test");
        assert!(task.due_at.is_some_and(|due| due > Utc::now().timestamp() && due < Utc::now().timestamp() + 86_400));
        assert_eq!(stand.events(olga).first().map(String::as_str), Some("task"));
        assert_eq!(stand.store.sends_of(olga).unwrap().len(), 1);
        // Someone waiting for a person does not join the email queue: there is no second task.
        stand.days_pass();
        assert_eq!(drain(&stand).await, 0);
        assert_eq!(stand.tasks().len(), 1);

        // Done: the task is closed, the sequence goes to the third step, at its time.
        assert!(step_done(&stand.store, olga, false).unwrap());
        let on = stand.prospect(olga);
        assert_eq!((on.status.as_str(), on.why.as_str(), on.step_done), ("writing", "", 2));
        assert!(on.next_at.unwrap() > Utc::now().timestamp() + 3 * 86_400);
        assert_eq!((stand.tasks().len(), stand.store.tasks(stand.user, true, 10).unwrap().len()), (0, 1));
        assert_eq!(stand.events(olga).first().map(String::as_str), Some("task_done"));
        // There is nothing to mark a second time.
        assert!(!step_done(&stand.store, olga, false).unwrap());
        assert_eq!(drain(&stand).await, 0);
        stand.days_pass();
        assert_eq!(drain(&stand).await, 1);
        assert_eq!(stand.store.sends_of(olga).unwrap().iter().map(|send| send.step).collect::<Vec<_>>(), vec![1, 3]);
    }

    /// Replied before the call: the task is removed by itself. A skipped
    /// step leads on without a task among the done ones; a manual step at the end of the sequence
    /// means waiting for a reply, not an endless "needs a decision".
    #[tokio::test]
    async fn task_goes_away_with_a_reply_and_a_skip_moves_the_sequence_on() {
        let stand = stand("plain");
        stand.manual(2, "chat", "Message {{name}} on WhatsApp", "");
        let olga = stand.lead("", "olga@blog.test", "Olga");
        let petr = stand.lead("", "petr@shop.test", "Petr");
        assert_eq!(drain(&stand).await, 2);
        // A step without a note is still a step: the sequence does not break off on it.
        assert_eq!(chain(stand.store.campaign_steps(stand.campaign).unwrap()).len(), 2);
        stand.days_pass();
        assert_eq!(drain(&stand).await, 0);
        // The task's own title, with substitutions.
        let mut titles: Vec<String> = stand.tasks().into_iter().map(|(title, _)| title).collect();
        titles.sort();
        assert_eq!(titles, vec!["Message Olga on WhatsApp".to_string(), "Message Petr on WhatsApp".to_string()]);

        // Olga replied by email without waiting for the message: her task is removed.
        let ours = stand.last_id(olga);
        stand.incoming(&format!(
            "From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: Re: Question\nMessage-ID: <o2@blog.test>\nIn-Reply-To: <{ours}>\n\nLet us discuss.\n"
        ));
        assert_eq!(stand.catch().unwrap().0.replies, 1);
        assert_eq!(stand.prospect(olga).status, "replied");
        assert_eq!(stand.store.sweep_prospect_tasks().unwrap(), 1);
        assert_eq!(stand.tasks(), vec![("Message Petr on WhatsApp".to_string(), Some(petr))]);

        // Petr was skipped: there is no task either in progress or among the done ones; his step is ahead.
        assert!(step_done(&stand.store, petr, true).unwrap());
        assert_eq!((stand.tasks().len(), stand.store.tasks(stand.user, true, 10).unwrap().len()), (0, 0));
        let on = stand.prospect(petr);
        assert_eq!((on.status.as_str(), on.step_done), ("writing", 2));
        assert_eq!(stand.events(petr).first().map(String::as_str), Some("task_skipped"));
        // There are no more steps: we wait for a reply for a week, then "no reply".
        assert!(on.next_at.unwrap() > Utc::now().timestamp() + 6 * 86_400);
        stand.days_pass();
        assert_eq!(drain(&stand).await, 0);
        assert_eq!((stand.prospect(petr).status.as_str(), stand.prospect(petr).why.as_str()), ("lost", "silent"));
    }

    /// Someone postponed wrote before the due date: that is a reply, there is no need
    /// to come back to them. A reply to the come-back email counts for it, not for the first email.
    #[tokio::test]
    async fn reply_from_postponed_cancels_come_back_and_reply_to_it_counts_for_it() {
        let stand = stand("plain");
        stand.step(0, "Shall we pick up our talk?", "Is now a good time?", false);
        let olga = stand.lead("", "olga@blog.test", "Olga");
        let petr = stand.lead("", "petr@shop.test", "Petr");
        assert_eq!(drain(&stand).await, 2);

        // Olga is postponed and writes herself without waiting for the due date.
        stand.store.set_prospect_later(olga, Utc::now().timestamp() + 60 * 86_400).unwrap();
        stand.incoming("From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: Let us discuss\nMessage-ID: <o1@blog.test>\n\nI have time now, let us discuss.\n");
        assert_eq!(stand.catch().unwrap().0.replies, 1);
        let now = stand.prospect(olga);
        assert_eq!((now.status.as_str(), now.next_at), ("replied", None));

        // Petr got the come-back email when due, in a new thread, with its own subject.
        // It does not go to Olga: she has no come-back due date any more.
        stand.store.set_prospect_later(petr, Utc::now().timestamp() - 1).unwrap();
        assert_eq!(drain(&stand).await, 1);
        assert_eq!(stand.store.sends_of(olga).unwrap().len(), 1);
        let back = stand.store.sends_of(petr).unwrap().pop().unwrap();
        assert_eq!((back.step, back.subject.as_str()), (0, "Shall we pick up our talk?"));
        // The come-back email went out before the reply arrived.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 100", [])?)).unwrap();
        stand.incoming(&format!(
            "From: Petr <petr@shop.test>\nTo: derek@fornax.test\nSubject: Re: Shall we pick up our talk?\nMessage-ID: <p1@shop.test>\nIn-Reply-To: <{}>\n\nYes, now is good.\n",
            back.message_id
        ));
        assert_eq!(stand.catch().unwrap().0.replies, 1);
        assert_eq!(stand.prospect(petr).status, "replied");

        // Olga replied to the first email, Petr to the come-back email.
        let report = stand.store.campaign_report(stand.campaign).unwrap();
        let replied = |step: i64| report.steps.iter().find(|line| line.step == step).map(|line| line.replied);
        assert_eq!((replied(1), replied(0)), (Some(1), Some(1)));
    }

    /// A campaign pass sends one email. "Everyone who is due" means
    /// passes until there are none; returns how many emails went out.
    async fn drain(stand: &Stand) -> usize {
        let mut sent = 0;
        loop {
            match run_campaign(&stand.store, &stand.campaign()).await.unwrap() {
                0 => return sent,
                more => sent += more,
            }
        }
    }

    /// A company with several recipients. The "stop the others" rule:
    /// everyone is written to, but once one replies, colleagues get no more
    /// emails. Without the rule everyone is on their own, as always.
    #[tokio::test]
    async fn one_from_a_company_replied_so_colleagues_get_no_more() {
        let stand = stand("plain");
        let rule = |rule: &str| stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET company_rule = ?1", [rule])?)).unwrap();
        rule("stop");
        let boss = stand.lead("", "boss@acme.test", "Director");
        let buyer = stand.lead("", "buyer@acme.test", "Buyer");
        let other = stand.lead("", "anna@other.test", "Anna");
        // On shared mail everyone is a stranger to each other: they have no company.
        let gmail = (stand.lead("", "ivan@gmail.com", "Ivan"), stand.lead("", "petr@gmail.com", "Petr"));
        assert_eq!((stand.prospect(boss).company.as_str(), stand.prospect(gmail.0).company.as_str()), ("acme.test", ""));

        // The first email goes to all five.
        assert_eq!(drain(&stand).await, 5);
        let ours = stand.last_id(boss);
        stand.incoming(&format!(
            "From: Director <boss@acme.test>\nTo: derek@fornax.test\nSubject: Re: Question\nMessage-ID: <r1@acme.test>\n\
             In-Reply-To: <{ours}>\nReferences: <{ours}>\n\nLet us discuss.\n"
        ));
        assert_eq!(stand.catch().unwrap().0.replies, 1);

        // The buyer from the same company waits for a person's decision, and the log says why.
        let held = stand.prospect(buyer);
        assert_eq!((held.status.as_str(), held.why.as_str(), held.next_at), ("hold", "colleague", None));
        let journal = stand.store.events_of(&[buyer], 5).unwrap().remove(&buyer).unwrap();
        assert_eq!((journal[0].kind.as_str(), journal[0].detail.as_str()), ("colleague", "boss@acme.test"));
        // Another company and neighbours on shared mail go their own way.
        assert!([other, gmail.0, gmail.1].iter().all(|id| stand.prospect(*id).status == "writing"));

        // Reminders are due: they go to three, not to the buyer.
        stand.days_pass();
        assert_eq!(drain(&stand).await, 3);
        assert_eq!(stand.store.sends_of(buyer).unwrap().len(), 1);

        // A new person from the same company was added after the reply:
        // the client will not write to them without asking.
        let late = stand.lead("", "cfo@acme.test", "CFO");
        assert_eq!(drain(&stand).await, 0);
        let waits = stand.prospect(late);
        assert_eq!((waits.status.as_str(), waits.why.as_str(), waits.step_done), ("hold", "colleague", 0));
        // The person decided: write. Their word outranks the rule: the email goes,
        // and the colleague's reply does not stop them a second time.
        stand.store.resume_prospect(late, None).unwrap();
        stand.store.log_event(late, "manual", "resume").unwrap();
        assert_eq!(drain(&stand).await, 1);
        assert_eq!((stand.prospect(late).status.as_str(), stand.prospect(late).step_done), ("writing", 1));

        // Without the rule one person's reply does not concern colleagues.
        rule("");
        let (cto, cfo) = (stand.lead("", "cto@beta.test", ""), stand.lead("", "cfo@beta.test", ""));
        drain(&stand).await;
        let ours = stand.last_id(cto);
        stand.incoming(&format!(
            "From: cto@beta.test\nTo: derek@fornax.test\nSubject: Re: Question\nMessage-ID: <r2@beta.test>\n\
             In-Reply-To: <{ours}>\nReferences: <{ours}>\n\nInteresting.\n"
        ));
        stand.catch().unwrap();
        assert_eq!((stand.prospect(cto).status.as_str(), stand.prospect(cfo).status.as_str()), ("replied", "writing"));
    }

    /// The "one at a time" rule: the next person in a company is written to only
    /// when it did not work out with the previous one: they stayed silent until the end of the sequence.
    #[tokio::test]
    async fn companies_are_written_to_in_turn_next_if_the_first_was_silent() {
        let stand = stand("plain");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET company_rule = 'queue'", [])?)).unwrap();
        let boss = stand.lead("", "boss@acme.test", "Director");
        let buyer = stand.lead("", "buyer@acme.test", "Buyer");
        let lone = stand.lead("", "anna@other.test", "Anna");

        // The first email goes to the first from the company and to the loner; the second waits for their turn.
        assert_eq!(drain(&stand).await, 2);
        assert_eq!((stand.prospect(boss).step_done, stand.prospect(buyer).step_done, stand.prospect(lone).step_done), (1, 0, 1));
        assert_eq!(stand.prospect(buyer).status, "ready");

        // A reminder to the first: the second still waits, since the first is in progress.
        stand.days_pass();
        assert_eq!(drain(&stand).await, 2);
        assert_eq!(stand.prospect(buyer).step_done, 0);

        // The third from the company joins the end of the same queue. But if a person puts them
        // back to work themselves, they do not wait for the queue: a person's word outranks it.
        let third = stand.lead("", "cfo@acme.test", "CFO");
        assert_eq!(drain(&stand).await, 0);
        stand.store.log_event(third, "manual", "resume").unwrap();
        assert_eq!(drain(&stand).await, 1);
        assert_eq!(stand.prospect(third).step_done, 1);

        // The first stayed silent until the end of the sequence. But the company has a conversation
        // going with the third, so the second waits for that too.
        stand.days_pass();
        drain(&stand).await;
        assert_eq!((stand.prospect(boss).status.as_str(), stand.prospect(boss).why.as_str()), ("lost", "silent"));
        assert_eq!((stand.prospect(buyer).status.as_str(), stand.prospect(buyer).step_done), ("ready", 0));

        // The third was silent too: the queue reaches the second.
        for _ in 0..3 {
            stand.days_pass();
            drain(&stand).await;
        }
        assert_eq!((stand.prospect(third).status.as_str(), stand.prospect(third).why.as_str()), ("lost", "silent"));
        assert_eq!((stand.prospect(buyer).status.as_str(), stand.prospect(buyer).step_done > 0), ("writing", true));
    }

    /// The cursor goes by time, not by email number: the database
    /// reuses numbers. The newest email was erased, the next one gets
    /// its number, and a cursor by numbers would have skipped the reply.
    #[tokio::test]
    async fn reply_with_an_erased_email_number_is_not_lost() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();

        let stale = stand.incoming("From: Someone <someone@else.test>\nTo: derek@fornax.test\nSubject: Hi\nMessage-ID: <x1@else.test>\n\nHi.\n");
        stand.catch().unwrap();
        stand.store.with_conn(|conn| Ok(conn.execute("DELETE FROM messages WHERE id = ?1", [stale])?)).unwrap();

        let reply = stand.incoming("From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: Replying\nMessage-ID: <x2@blog.test>\n\nYes, interesting.\n");
        assert_eq!(reply, stale, "the database gave the new email the erased one's number");
        assert_eq!(stand.catch().unwrap().0.replies, 1);
        assert_eq!(stand.prospect(olga).status, "replied");
    }

    /// A batch of emails is cut at a second boundary, not in the middle of one: otherwise
    /// the tail of the second would stay unprocessed behind the cursor.
    #[tokio::test]
    async fn large_batch_of_mail_is_processed_without_losses() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let (early, late) = (stand.clock.get() + 10, stand.clock.get() + 20);

        for _ in 0..150 {
            stand.filler(early);
        }
        for _ in 0..60 {
            stand.filler(late);
        }
        // The reply is last in the late second: it does not fit in the first batch
        // of two hundred.
        let reply = stand.incoming("From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: Replying\nMessage-ID: <b1@blog.test>\n\nYes, interesting.\n");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE messages SET indexed_at = ?1 WHERE id = ?2", rusqlite::params![late, reply])?)).unwrap();
        stand.clock.set(late);

        // The first pass takes the early second whole and stops at
        // its boundary; the reply waits for the second pass.
        assert_eq!(stand.catch().unwrap().0.replies, 0);
        assert_eq!(stand.store.outreach_cursor().unwrap(), Some(early));
        assert_eq!(stand.catch().unwrap().0.replies, 1);
        assert_eq!(stand.prospect(olga).status, "replied");
        assert_eq!(stand.store.outreach_cursor().unwrap(), Some(late));

        // Two hundred emails of one second are an archive import: we pass it by
        // rather than getting stuck on it forever.
        let bulk = late + 10;
        for _ in 0..230 {
            stand.filler(bulk);
        }
        stand.clock.set(bulk);
        stand.catch().unwrap();
        assert_eq!(stand.store.outreach_cursor().unwrap(), Some(bulk));
    }

    /// An email already counted as a reply does not stop the sequence a second time:
    /// it was moved to another folder from a phone and landed in the index
    /// anew, while the person meanwhile put the recipient back to work.
    #[tokio::test]
    async fn old_reply_landing_in_the_index_again_is_not_a_reply() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();

        let raw = "From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: Replying\nMessage-ID: <o1@blog.test>\n\nLet us talk later.\n";
        let first = stand.incoming(raw);
        assert_eq!(stand.catch().unwrap().0.replies, 1);
        let received: i64 = stand.store.with_conn(|conn| Ok(conn.query_row("SELECT received_at FROM messages WHERE id = ?1", [first], |row| row.get(0))?)).unwrap();

        stand.store.resume_prospect(olga, None).unwrap();
        assert_eq!(stand.prospect(olga).status, "writing");

        // The same email as a new record, with the same arrival time.
        let again = stand.incoming(raw);
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE messages SET received_at = ?1 WHERE id = ?2", rusqlite::params![received, again])?)).unwrap();
        assert_eq!(stand.catch().unwrap().0.replies, 0);
        assert_eq!(stand.prospect(olga).status, "writing");

        // And an email that arrived long before the campaign and got into the index
        // now (moving an old mailbox) is not about it at all.
        let vera = stand.lead("seo.test", "vera@seo.test", "Vera");
        // Two passes: the first sends the reminder to Olga, the second the email to Vera.
        for _ in 0..2 {
            stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60", [])?)).unwrap();
            run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        }
        assert_eq!(stand.prospect(vera).step_done, 1);
        let old = stand.incoming("From: Vera <vera@seo.test>\nTo: derek@fornax.test\nSubject: An old email\nMessage-ID: <v0@seo.test>\n\nDays gone by.\n");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE messages SET received_at = received_at - 864000 WHERE id = ?1", [old])?)).unwrap();
        assert_eq!(stand.catch().unwrap().0.replies, 0);
        assert_eq!(stand.prospect(vera).status, "writing");
    }

    #[tokio::test]
    async fn reply_by_a_new_email_is_found_by_address_and_a_stranger_email_is_nobodys() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        let vera = stand.lead("seo.test", "vera@seo.test", "Vera");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60", [])?)).unwrap();
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();

        // Olga writes a new email, without a reference to ours.
        stand.incoming("From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: About your email\nMessage-ID: <n1@blog.test>\n\nLet us discuss.\n");
        // A stranger: nobody's reply.
        stand.incoming("From: Someone <someone@else.test>\nTo: derek@fornax.test\nSubject: Hi\nMessage-ID: <n2@else.test>\n\nHow are you?\n");
        // Vera's colleague writes from their own address on the same company domain.
        stand.incoming("From: Gleb <gleb@seo.test>\nTo: derek@fornax.test\nSubject: You wrote to Vera\nMessage-ID: <n3@seo.test>\n\nShe is away, I will reply.\n");

        assert_eq!(stand.catch().unwrap().0.replies, 2);
        assert_eq!(stand.prospect(olga).status, "replied");
        assert_eq!(stand.prospect(vera).status, "replied");
    }

    #[tokio::test]
    async fn on_shared_mail_a_domain_neighbour_is_not_a_reply() {
        let stand = stand("plain");
        let ivan = stand.lead("", "ivan@gmail.com", "Ivan");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();

        stand.incoming("From: Somebody <other@gmail.com>\nTo: derek@fornax.test\nSubject: Hi\nMessage-ID: <g1@gmail.com>\n\nThis is a different person.\n");
        assert_eq!(stand.catch().unwrap().0, Caught::default());
        assert_eq!(stand.prospect(ivan).status, "writing");
    }

    #[tokio::test]
    async fn auto_reply_does_not_stop_the_sequence_but_pushes_it_back() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let ours = stand.last_id(olga);
        stand.days_pass();

        stand.incoming(&format!(
            "From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: Auto-reply: on vacation\nMessage-ID: <a1@blog.test>\n\
             In-Reply-To: <{ours}>\nAuto-Submitted: auto-replied\n\nI am on vacation until October 20.\n"
        ));
        let (caught, _) = stand.catch().unwrap();
        assert_eq!((caught.replies, caught.autos), (0, 1));

        let now = stand.prospect(olga);
        assert_eq!(now.status, "writing");
        // The reminder was about to go: now it is several days away.
        assert!(now.next_at.unwrap() > Utc::now().timestamp() + 3 * 86400);
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);
        assert_eq!(stand.events(olga), vec!["auto", "sent"]);
    }

    #[tokio::test]
    async fn request_not_to_write_goes_to_the_stop_list() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let ours = stand.last_id(olga);

        stand.incoming(&format!(
            "From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: Re: Question about blog.test\nMessage-ID: <s1@blog.test>\n\
             In-Reply-To: <{ours}>\n\nPlease unsubscribe me.\n\n> Hello, Olga!\n"
        ));
        assert_eq!(stand.catch().unwrap().0.replies, 1);

        let now = stand.prospect(olga);
        assert_eq!((now.status.as_str(), now.why.as_str()), ("lost", "unsubscribed"));
        assert_eq!(stand.store.suppressed(stand.user, "OLGA@blog.test").unwrap().as_deref(), Some("asked"));
        // This person can no longer be added to another campaign.
        let second = stand.store.create_campaign(stand.user, "Second", "", "plain", "en", "", "").unwrap();
        let second = stand.store.campaign(second).unwrap().unwrap();
        let again = Lead { email: "olga@blog.test".into(), ..Default::default() };
        assert_eq!(stand.store.add_prospect(&second, &again).unwrap(), Added::Stopped);
    }

    #[tokio::test]
    async fn late_reply_after_silence_is_still_a_reply() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        for _ in 0..3 {
            run_campaign(&stand.store, &stand.campaign()).await.unwrap();
            stand.days_pass();
        }
        assert_eq!(stand.prospect(olga).why, "silent");

        stand.incoming("From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: Sorry for the delay\nMessage-ID: <l1@blog.test>\n\nOnly just saw this. Interesting!\n");
        assert_eq!(stand.catch().unwrap().0.replies, 1);
        assert_eq!(stand.prospect(olga).status, "replied");
    }

    fn bounce_of(to: &str, original: &str, status: &str, said: &str) -> String {
        format!(
            "From: MAILER-DAEMON@mail.fornax.test (Mail Delivery System)\nTo: derek@fornax.test\n\
             Subject: Undelivered Mail Returned to Sender\nMessage-ID: <b-{to}@mail.fornax.test>\nMIME-Version: 1.0\n\
             Content-Type: multipart/report; report-type=delivery-status; boundary=\"BB\"\n\n\
             --BB\nContent-Type: text/plain; charset=utf-8\n\nYour message could not be delivered.\n\n\
             --BB\nContent-Type: message/delivery-status\n\nReporting-MTA: dns; mail.fornax.test\n\n\
             Final-Recipient: rfc822; {to}\nAction: failed\nStatus: {status}\nDiagnostic-Code: smtp; {said}\n\n\
             --BB\nContent-Type: text/rfc822-headers\n\nMessage-ID: <{original}>\nSubject: Vopros\n\n--BB--\n"
        )
    }

    #[tokio::test]
    async fn bounce_buries_the_address_but_a_spam_refusal_does_not() {
        let stand = stand("links");
        let gone = stand.lead("gone.test", "nobody@gone.test", "Nobody");
        let strict = stand.lead("strict.test", "boss@strict.test", "Boss");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60", [])?)).unwrap();
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();

        // The address does not exist.
        stand.incoming(&bounce_of("nobody@gone.test", &stand.last_id(gone), "5.1.1", "550 5.1.1 User unknown"));
        // We were taken for spam: the address is alive.
        stand.incoming(&bounce_of("boss@strict.test", &stand.last_id(strict), "5.7.1", "554 5.7.1 Message rejected as spam"));
        let (caught, halted) = stand.catch().unwrap();
        assert_eq!((caught.bounces, caught.replies, halted.len()), (2, 0, 0));

        let dead = stand.prospect(gone);
        assert_eq!((dead.status.as_str(), dead.why.as_str()), ("lost", "bounced"));
        assert_eq!(stand.store.suppressed(stand.user, "nobody@gone.test").unwrap().as_deref(), Some("bounced"));
        let journal = stand.store.events_of(&[gone], 5).unwrap().remove(&gone).unwrap();
        assert_eq!((journal[0].kind.as_str(), journal[0].detail.as_str()), ("bounced", "5.1.1 · 550 5.1.1 User unknown"));

        let blocked = stand.prospect(strict);
        assert_eq!((blocked.status.as_str(), blocked.why.as_str()), ("lost", "blocked"));
        assert_eq!(stand.store.suppressed(stand.user, "boss@strict.test").unwrap(), None);

        // The same bounce a second time (the server sent a copy) does not count.
        stand.incoming(&bounce_of("nobody@gone.test", &stand.last_id(gone), "5.1.1", "550 5.1.1 User unknown"));
        assert_eq!(stand.catch().unwrap().0.bounces, 0);

        // The report sees both bounces.
        let report = stand.store.campaign_report(stand.campaign).unwrap();
        assert_eq!((report.sent, report.bounced, report.steps[0].bounced), (2, 2, 2));
    }

    #[tokio::test]
    async fn processed_service_mail_is_removed_and_a_person_email_goes_to_the_webhook() {
        let stand = stand("links");
        let gone = stand.lead("gone.test", "nobody@gone.test", "Nobody");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60", [])?)).unwrap();
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        // The owner asked to be told about campaign replies and incoming mail.
        let key = crate::crypto::MasterKey::for_tests();
        stand.store.create_webhook(&key, stand.user, "crm", "https://crm.example/h", &["outreach".to_string(), "mail".to_string()]).unwrap();

        let bounce = stand.incoming(&bounce_of("nobody@gone.test", &stand.last_id(gone), "5.1.1", "550 5.1.1 User unknown"));
        let ours = stand.last_id(olga);
        let reply = stand.incoming(&format!(
            "From: Olga <olga@blog.test>\nTo: derek@fornax.test\nSubject: Re: Question about blog.test\n\
             Message-ID: <r1@blog.test>\nIn-Reply-To: <{ours}>\nReferences: <{ours}>\n\nYes, interesting.\n"
        ));
        let stray = stand.incoming("From: Somebody <someone@else.test>\nTo: derek@fornax.test\nSubject: Hi\nMessage-ID: <s1@else.test>\n\nJust an email.\n");
        let (caught, _) = stand.catch().unwrap();
        assert_eq!((caught.bounces, caught.replies), (1, 1));
        // Only a processed bounce is removed: a person reads the reply and the stranger's email themselves.
        assert_eq!(caught.tidy, vec![bounce]);

        let said: Vec<(String, i64)> = stand
            .store
            .with_conn(|conn| {
                let mut stmt = conn.prepare("SELECT event, json_extract(body, '$.data.id') IS NOT NULL, coalesce(json_extract(body, '$.data.message'), json_extract(body, '$.data.id')) FROM webhook_calls ORDER BY id")?;
                let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(2)?)))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        // A campaign reply is both a "replied" event and an email; a stranger's email is an email; nothing about the bounce.
        assert_eq!(said, vec![("outreach.replied".to_string(), reply), ("mail.received".to_string(), reply), ("mail.received".to_string(), stray)]);
        let body: String = stand.store.with_conn(|conn| Ok(conn.query_row("SELECT body FROM webhook_calls ORDER BY id LIMIT 1", [], |row| row.get(0))?)).unwrap();
        let data = &serde_json::from_str::<serde_json::Value>(&body).unwrap()["data"];
        assert_eq!((data["site"].as_str(), data["email"].as_str(), data["from"].as_str(), data["campaign"].as_str()),
                   (Some("blog.test"), Some("olga@blog.test"), Some("olga@blog.test"), Some("Trial")));

        // The same bounce a second time carries nothing new, but it is a service email too.
        let again = stand.incoming(&bounce_of("nobody@gone.test", &stand.last_id(gone), "5.1.1", "550 5.1.1 User unknown"));
        let (caught, _) = stand.catch().unwrap();
        assert_eq!((caught.bounces, caught.tidy.clone()), (0, vec![again]));

        // What is removed is what is still in the inbox, and only if the mailbox owner does not mind.
        let targets = |ids: &[i64]| stand.store.tidy_targets(ids).unwrap().into_iter().map(|t| t.0).collect::<Vec<_>>();
        assert_eq!(targets(&[bounce, again]), vec![bounce, again]);
        assert!(stand.store.tidies_service(stand.user));
        stand.store.set_tidy_service(stand.user, false).unwrap();
        assert!(!stand.store.tidies_service(stand.user) && targets(&[bounce, again]).is_empty());
        stand.store.set_tidy_service(stand.user, true).unwrap();
        assert_eq!(targets(&[bounce]), vec![bounce]);
        assert!(targets(&[]).is_empty() && targets(&[999_999]).is_empty());
    }

    #[tokio::test]
    async fn bounce_without_a_message_id_is_found_by_address() {
        let stand = stand("links");
        let gone = stand.lead("gone.test", "nobody@gone.test", "Nobody");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();

        // A bounce in words, without our Message-ID.
        stand.incoming(
            "From: MAILER-DAEMON@mx.old.test\nTo: derek@fornax.test\nSubject: failure notice\nMessage-ID: <q1@mx.old.test>\n\n\
             Hi. This is the qmail-send program.\n\n<nobody@gone.test>:\n550 5.1.1 Sorry, no mailbox here by that name.\n",
        );
        assert_eq!(stand.catch().unwrap().0.bounces, 1);
        assert_eq!(stand.prospect(gone).why, "bounced");
    }

    #[tokio::test]
    async fn campaign_stops_itself_when_emails_bounce() {
        let stand = stand("links");
        let mut ids = Vec::new();
        for n in 0..6 {
            let id = stand.lead(&format!("gone{n}.test"), &format!("nobody@gone{n}.test"), "Nobody");
            run_campaign(&stand.store, &stand.campaign()).await.unwrap();
            stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60, sent_at = queued_at", [])?)).unwrap();
            ids.push(id);
        }

        // Four bounces: no trouble yet.
        for (n, id) in ids.iter().enumerate().take(4) {
            stand.incoming(&bounce_of(&format!("nobody@gone{n}.test"), &stand.last_id(*id), "5.1.1", "550 user unknown"));
        }
        let (_, halted) = stand.catch().unwrap();
        assert!(halted.is_empty());
        assert!(stand.campaign().running());

        // The fifth: stop, and the reason is stated.
        stand.incoming(&bounce_of("nobody@gone4.test", &stand.last_id(ids[4]), "5.1.1", "550 user unknown"));
        let (_, halted) = stand.catch().unwrap();
        assert_eq!(halted.len(), 1);
        let campaign = stand.campaign();
        assert_eq!((campaign.status.as_str(), campaign.paused_why.as_str()), ("paused", "bounces:5:6"));

        // A manual start clears the reason.
        stand.store.set_campaign_status(stand.user, stand.campaign, "running").unwrap();
        assert_eq!(stand.campaign().paused_why, "");

        // With zero in the setting the campaign does not stop by itself.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET bounce_stop = 0", [])?)).unwrap();
        stand.incoming(&bounce_of("nobody@gone5.test", &stand.last_id(ids[5]), "5.1.1", "550 user unknown"));
        assert!(stand.catch().unwrap().1.is_empty());
        assert!(stand.campaign().running());
    }

    // ── The send queue reports ───────────────────────────────────────────

    #[tokio::test]
    async fn sending_server_refusal_tells_the_address_from_our_own_trouble() {
        let stand = stand("links");
        let gone = stand.lead("gone.test", "nobody@gone.test", "Nobody");
        let fine = stand.lead("fine.test", "vera@fine.test", "Vera");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60", [])?)).unwrap();
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let outbox: Vec<i64> = stand.store.list_outbox(stand.user).unwrap().iter().map(|mail| mail.id).collect();

        // The server rejected the recipient: that is a bounce.
        on_failed(&stand.store, outbox[0], "the server did not accept the email: Unexpected reply: Code: 550, Enhanced code: 5.1.1, Message: User unknown").unwrap();
        let dead = stand.prospect(gone);
        assert_eq!((dead.status.as_str(), dead.why.as_str()), ("lost", "bounced"));
        assert!(stand.store.suppressed(stand.user, "nobody@gone.test").unwrap().is_some());

        // The server did not let us in: the recipient is not at fault and waits for a decision.
        on_failed(&stand.store, outbox[1], "cannot connect to SMTP: Authentication failed: Code: 535").unwrap();
        let waits = stand.prospect(fine);
        assert_eq!((waits.status.as_str(), waits.why.as_str()), ("hold", "unsent"));
        assert!(stand.store.suppressed(stand.user, "vera@fine.test").unwrap().is_none());

        // The email went out after all ("send now"): the recipient is back in the sequence.
        on_sent(&stand.store, outbox[1]).unwrap();
        let back = stand.prospect(fine);
        assert_eq!((back.status.as_str(), back.why.as_str(), back.step_done), ("writing", "", 1));
        assert!(back.next_at.is_some());
    }

    #[tokio::test]
    async fn email_taken_off_sending_returns_the_step() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let queued = stand.store.list_outbox(stand.user).unwrap()[0].clone();
        assert_eq!(queued.kind, "campaign");

        on_cancelled(&stand.store, queued.id).unwrap();
        let now = stand.prospect(olga);
        assert_eq!((now.status.as_str(), now.why.as_str(), now.step_done), ("hold", "cancelled", 0));
        assert!(stand.store.sends_of(olga).unwrap().is_empty());
        assert_eq!(stand.store.campaign_report(stand.campaign).unwrap().sent, 0);
    }

    // ── Unsubscribe ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn unsubscribe_stops_all_campaigns_and_survives_deletion() {
        let stand = stand("links");
        let olga = stand.lead("blog.test", "olga@blog.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();

        // The same person in a second campaign, not started yet.
        let second = stand.store.create_campaign(stand.user, "Second", "", "plain", "en", "", "").unwrap();
        let second = stand.store.campaign(second).unwrap().unwrap();
        let twin = match stand.store.add_prospect(&second, &Lead { email: "olga@blog.test".into(), ..Default::default() }).unwrap() {
            Added::New(id) => id,
            other => panic!("{other:?}"),
        };

        opt_out(&stand.store, &stand.campaign(), &stand.prospect(olga), "unsubscribed", "").unwrap();
        assert_eq!(stand.prospect(olga).why, "unsubscribed");
        assert_eq!(stand.prospect(twin).status, "lost");
        assert_eq!(stand.store.suppressed(stand.user, "olga@blog.test").unwrap().as_deref(), Some("unsubscribed"));

        // Unsubscribing does not cancel an agreement.
        let vera = stand.lead("seo.test", "vera@seo.test", "Vera");
        stand.store.set_prospect_state(vera, "agreed", "").unwrap();
        opt_out(&stand.store, &stand.campaign(), &stand.prospect(vera), "unsubscribed", "").unwrap();
        assert_eq!(stand.prospect(vera).status, "agreed");
        assert!(stand.store.suppressed(stand.user, "vera@seo.test").unwrap().is_some());

        // The campaign was deleted, but the email's token still leads to the owner
        // and the address: a link from an already sent email has to work.
        let token: String = stand
            .store
            .with_conn(|conn| Ok(conn.query_row("SELECT token FROM campaign_sends LIMIT 1", [], |row| row.get(0))?))
            .unwrap();
        stand.store.delete_campaign(stand.user, stand.campaign).unwrap();
        let send = stand.store.send_by_token(&token).unwrap().expect("the record of the email remained");
        assert_eq!((send.user_id, send.to_addr.as_str(), send.campaign_id, send.prospect_id), (stand.user, "olga@blog.test", 0, 0));
        assert!(stand.store.prospect(olga).unwrap().is_none());
    }

    // ── Address check ────────────────────────────────────────────────────

    #[tokio::test]
    async fn invalid_address_is_filtered_out_before_the_email() {
        let stand = stand("plain");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET verify = 1", [])?)).unwrap();
        let add = |email: &str| match stand.store.add_prospect(&stand.campaign(), &Lead { email: email.into(), ..Default::default() }).unwrap() {
            Added::New(id) => id,
            other => panic!("{other:?}"),
        };
        let typo = add("vasya@gmial.com");
        let temp = add("x@mailinator.com");
        let stopped = add("stop@firm.test");
        stand.store.suppress(stand.user, "@firm.test", "manual", "").unwrap();

        assert_eq!(check_addresses(&stand.store).await.unwrap(), 3);
        let why = |id: i64| {
            let p = stand.prospect(id);
            (p.status, p.why)
        };
        assert_eq!(why(typo), ("lost".into(), "typo".into()));
        assert_eq!(why(temp), ("lost".into(), "disposable".into()));
        assert_eq!(why(stopped), ("lost".into(), "suppressed".into()));
        // Typos in the log, as they should be.
        let journal = stand.store.events_of(&[typo], 5).unwrap().remove(&typo).unwrap();
        assert_eq!((journal[0].kind.as_str(), journal[0].detail.as_str()), ("typo", "vasya@gmail.com"));
        // None of them will get an email.
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn robot_does_not_write_to_someone_who_wrote_to_us_without_asking() {
        let stand = stand("plain");
        // The domain mail check is not touched here: it goes to the network.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET verify = 0", [])?)).unwrap();
        stand.incoming("From: Olga <olga@partner.test>\nTo: derek@fornax.test\nSubject: Invoice\nMessage-ID: <k1@partner.test>\n\nSending the invoice.\n");
        stand.catch().unwrap();

        let add = |email: &str| match stand.store.add_prospect(&stand.campaign(), &Lead { email: email.into(), name: "Name".into(), ..Default::default() }).unwrap() {
            Added::New(id) => id,
            other => panic!("{other:?}"),
        };
        let known = add("olga@partner.test");
        let fresh = add("new@partner.test");
        // Until the address is checked, there is no email.
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 0);

        check_addresses(&stand.store).await.unwrap();
        let held = stand.prospect(known);
        assert_eq!((held.status.as_str(), held.why.as_str()), ("hold", "known"));
        assert_eq!(stand.prospect(fresh).status, "ready");

        // The email goes only to a stranger.
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 1);
        assert_eq!(stand.queue()[0].0, "new@partner.test");

        // The person decided to write to the acquaintance too: puts them back to work, and
        // the check does not stop them a second time.
        stand.store.resume_prospect(known, None).unwrap();
        check_addresses(&stand.store).await.unwrap();
        assert_eq!(stand.prospect(known).status, "ready");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60", [])?)).unwrap();
        assert_eq!(run_campaign(&stand.store, &stand.campaign()).await.unwrap(), 1);
    }

    fn complaint_about(token: &str, original: &str) -> String {
        format!(
            "From: feedback@fbl.mail.test\nTo: derek@fornax.test\nSubject: FW: Vopros\nMessage-ID: <c-{token}@fbl.mail.test>\nMIME-Version: 1.0\n\
             Content-Type: multipart/report; report-type=feedback-report; boundary=\"FF\"\n\n\
             --FF\nContent-Type: text/plain; charset=utf-8\n\nThis is an email abuse report.\n\n\
             --FF\nContent-Type: message/feedback-report\n\nFeedback-Type: abuse\nVersion: 1\n\n\
             --FF\nContent-Type: text/rfc822-headers\n\nMessage-ID: <{original}>\nX-Mailrust-Id: {token}\nSubject: Vopros\n\n--FF--\n"
        )
    }

    #[tokio::test]
    async fn complaint_on_a_campaign_email_stops_the_recipient_for_good() {
        let stand = stand("plain");
        let olga = stand.lead("", "olga@partner.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        // The email carries its token in a header: that is how a complaint finds it.
        let letter = stand.queue().remove(0).2;
        let token: String = letter
            .lines()
            .find_map(|line| line.strip_prefix("X-Mailrust-Id: "))
            .expect("the campaign email has no token")
            .trim()
            .to_string();
        assert_eq!(stand.store.send_by_token(&token).unwrap().map(|send| send.prospect_id), Some(olga));

        // The service scrubbed everything except the email's headers.
        stand.incoming(&complaint_about(&token, "no-such@else.test"));
        let (caught, halted) = stand.catch().unwrap();
        assert_eq!((caught.complaints, caught.bounces, caught.replies, halted.len()), (1, 0, 0, 0));

        let now = stand.prospect(olga);
        assert_eq!((now.status.as_str(), now.why.as_str()), ("lost", "complained"));
        assert_eq!(stand.store.suppressed(stand.user, "olga@partner.test").unwrap().as_deref(), Some("complained"));
        assert_eq!(stand.events(olga), vec!["complained", "sent"]);

        // The same complaint a second time is no longer an event; nor is a complaint on someone else's email.
        stand.incoming(&complaint_about(&token, "no-such@else.test"));
        assert_eq!(stand.catch().unwrap().0, Caught::default());
        stand.incoming(&complaint_about(&"f".repeat(32), "stranger@else.test"));
        assert_eq!(stand.catch().unwrap().0, Caught::default());
    }

    #[test]
    fn bounce_and_complaint_on_a_newsletter_email_are_processed_by_the_same_pass() {
        use crate::store::mailing::{Imported, IssueEdit, NewSubscriber};

        let stand = stand("plain");
        let store = &stand.store;
        let list_id = store.create_list(stand.user, "News", Some(stand.account), "en").unwrap();
        let list = store.mailing_list(list_id).unwrap().unwrap();
        let add = |email: &str| match store.import_subscriber(&list, &NewSubscriber { email: email.into(), ..Default::default() }, "import").unwrap() {
            Imported::New(id) => store.subscriber(id).unwrap().unwrap(),
            other => panic!("{other:?}"),
        };
        let (gone, angry) = (add("gone@site.test"), add("angry@site.test"));

        let issue = store.create_issue(list.id).unwrap();
        store.save_issue(issue, &IssueEdit { subject: "Issue".into(), per_hour: 600, ..Default::default() }).unwrap();
        store.schedule_issue(issue, None).unwrap();
        store.start_issue(issue, Utc::now().timestamp() + 1, 2, &[]).unwrap();
        let sent = |who: &crate::store::mailing::Subscriber, id: &str| {
            let delivery = store.open_delivery(issue, who, stand.account).unwrap();
            store.set_delivery_message(delivery.id, id).unwrap();
            store.delivery_sent(delivery.id).unwrap();
            delivery
        };
        sent(&gone, "n1@fornax.test");
        let to_angry = sent(&angry, "n2@fornax.test");

        // The same address is also written to by a campaign. The bounce named the newsletter email,
        // so it goes there, not to "the last campaign email to this address".
        let lead = stand.lead("", "gone@site.test", "Nobody");
        store.record_send(
            &NewSend {
                user_id: stand.user,
                campaign_id: stand.campaign,
                prospect_id: lead,
                step: 1,
                variant: 0,
                account_id: stand.account,
                to_addr: "gone@site.test".into(),
                subject: "Question".into(),
                message_id: "c1@fornax.test".into(),
                token: crate::store::outreach::new_token().unwrap(),
            },
            777,
        )
        .unwrap();

        stand.incoming(&bounce_of("gone@site.test", "n1@fornax.test", "5.1.1", "550 5.1.1 User unknown"));
        stand.incoming(&complaint_about(&to_angry.token, "n2@fornax.test"));
        let (caught, halted) = stand.catch().unwrap();
        assert_eq!((caught.bounces, caught.complaints, halted.len()), (1, 1, 0));

        assert_eq!(store.subscriber(gone.id).unwrap().unwrap().status, "bounced");
        assert_eq!(store.subscriber(angry.id).unwrap().unwrap().status, "complained");
        assert_eq!(store.suppressed(stand.user, "gone@site.test").unwrap().as_deref(), Some("bounced"));
        assert_eq!(store.suppressed(stand.user, "angry@site.test").unwrap().as_deref(), Some("complained"));
        let stats = store.issue_stats(issue).unwrap();
        assert_eq!((stats.bounced, stats.complained), (1, 1));
        // The campaign email is not marked as bounced: the bounce was not on it.
        assert_eq!(store.recent_trouble(stand.campaign, 30).unwrap().1, 0);
        assert!(stand.events(lead).iter().all(|kind| kind != "bounced"), "{:?}", stand.events(lead));
    }

    #[test]
    fn markup_for_counting_repeats_the_text_paragraph_for_paragraph() {
        let text = "Hello, <Olga>!\n\nWriting about https://blog.test/post?a=1&b=2. Also: (http://x.test/y)\nand again https://blog.test/post?a=1&b=2\n\nUnsubscribe: https://m.test/u/abc";
        let (html, links) = tracked_html(text, true, true, "https://m.test", "tok");
        assert_eq!(links, vec!["https://blog.test/post?a=1&b=2".to_string(), "http://x.test/y".to_string()]);
        assert_eq!(
            html,
            "<html><body>\n<p>Hello, &lt;Olga&gt;!</p>\n\
             <p>Writing about <a href=\"https://m.test/t/c/tok/0\">https://blog.test/post?a=1&amp;b=2</a>. Also: (<a href=\"https://m.test/t/c/tok/1\">http://x.test/y</a>)<br>\n\
             and again <a href=\"https://m.test/t/c/tok/0\">https://blog.test/post?a=1&amp;b=2</a></p>\n\
             <p>Unsubscribe: <a href=\"https://m.test/u/abc\">https://m.test/u/abc</a></p>\n\
             <img src=\"https://m.test/t/o/tok.gif\" alt=\"\" width=\"1\" height=\"1\">\n</body></html>\n"
        );

        // Opens only: links lead directly, the only counter is the image.
        let (html, links) = tracked_html("See https://blog.test/a", false, true, "https://m.test", "tok");
        assert!(links.is_empty() && html.contains("<a href=\"https://blog.test/a\">") && html.contains("/t/o/tok.gif"));
        // Clicks only: there is no image.
        let (html, links) = tracked_html("See https://blog.test/a", true, false, "https://m.test", "tok");
        assert!(links.len() == 1 && !html.contains("<img"));
        // "https://" without an address is words, not a link.
        let (html, links) = tracked_html("An address starts with https://, not with http://.", true, false, "https://m.test", "tok");
        assert!(links.is_empty() && !html.contains("<a "), "{html}");
        assert!(html.contains("<p>An address starts with https://, not with http://.</p>"), "{html}");
    }

    #[tokio::test]
    async fn counting_opens_and_clicks_in_a_campaign_only_on_a_person_word() {
        let stand = stand("plain");
        let olga = stand.lead("", "olga@partner.test", "Olga");
        stand.step(1, "Question", "Hello!\n\nSee https://fornax.test/vin for the breakdown.", true);

        // By default the email is plain text, without a single counter.
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let plain = stand.queue().remove(0).2;
        assert!(!plain.contains("text/html") && !plain.contains("/t/o/") && !plain.contains("/t/c/"), "{plain}");

        // The person turned counting on: the next email also goes as markup.
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET track_opens = 1, track_clicks = 1", [])?)).unwrap();
        let ivan = stand.lead("", "ivan@site.test", "Ivan");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60", [])?)).unwrap();
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let letter = stand.queue().into_iter().find(|mail| mail.0 == "ivan@site.test").unwrap().2;
        let token: String = letter.lines().find_map(|line| line.strip_prefix("X-Mailrust-Id: ")).unwrap().trim().to_string();
        let parsed = mail_parser::MessageParser::default().parse(letter.as_bytes()).unwrap();
        let (html, text) = (parsed.body_html(0).unwrap().into_owned(), parsed.body_text(0).unwrap().into_owned());
        assert!(html.contains(&format!("href=\"https://mailrust.com/t/c/{token}/0\"")) && html.contains(&format!("/t/o/{token}.gif")), "{html}");
        // The unsubscribe link leads directly, both in the markup and in the text; the email text is unchanged.
        assert!(html.contains(&format!("href=\"https://mailrust.com/u/{token}\"")), "{html}");
        assert!(text.contains("https://fornax.test/vin") && !text.contains("/t/c/"), "{text}");

        // An open and a click are recorded on the email and, once each, in the recipient's log.
        assert!(opened(&stand.store, &token).unwrap());
        assert!(opened(&stand.store, &token).unwrap());
        assert_eq!(clicked(&stand.store, &token, 0).unwrap().as_deref(), Some("https://fornax.test/vin"));
        clicked(&stand.store, &token, 0).unwrap();
        assert_eq!(clicked(&stand.store, &token, 5).unwrap(), None);
        assert!(!opened(&stand.store, &"0".repeat(32)).unwrap());
        assert_eq!(clicked(&stand.store, &"0".repeat(32), 0).unwrap(), None);
        assert_eq!(stand.events(ivan), vec!["clicked", "opened", "sent"]);
        assert_eq!(stand.events(olga), vec!["sent"]);

        let report = stand.store.campaign_report(stand.campaign).unwrap();
        assert_eq!((report.sent, report.opened, report.clicked), (2, 1, 1));
    }

    #[tokio::test]
    async fn with_own_link_address_the_campaign_email_goes_through_it() {
        let stand = stand("plain");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaigns SET track_opens = 1, track_clicks = 1", [])?)).unwrap();
        stand.step(1, "Question", "Hello!\n\nSee https://fornax.test/vin for the breakdown.", true);
        let letter_to = |email: &str| -> (String, String, String) {
            let raw = stand.queue().into_iter().find(|mail| mail.0 == email).unwrap().2;
            let token: String = raw.lines().find_map(|line| line.strip_prefix("X-Mailrust-Id: ")).unwrap().trim().to_string();
            let parsed = mail_parser::MessageParser::default().parse(raw.as_bytes()).unwrap();
            (raw.clone(), token, parsed.body_html(0).unwrap().into_owned())
        };

        // The address is recorded but not checked: it does not go into the email.
        stand.store.set_link_domain("fornax.test", "link.fornax.test", stand.user).unwrap();
        stand.lead("", "olga@partner.test", "Olga");
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let (raw, token, html) = letter_to("olga@partner.test");
        assert!(html.contains(&format!("https://mailrust.com/t/c/{token}/0")) && !raw.contains("link.fornax.test"), "{raw}");

        // Checked: everything in the email that leads to the client goes through it:
        // the click, the open counter, the unsubscribe in the text and in the header.
        stand.store.note_link_check("fornax.test", "", true).unwrap();
        stand.lead("", "ivan@site.test", "Ivan");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60", [])?)).unwrap();
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let (raw, token, html) = letter_to("ivan@site.test");
        assert!(html.contains(&format!("href=\"https://link.fornax.test/t/c/{token}/0\"")), "{html}");
        assert!(html.contains(&format!("src=\"https://link.fornax.test/t/o/{token}.gif\"")), "{html}");
        assert!(html.contains(&format!("href=\"https://link.fornax.test/u/{token}\"")), "{html}");
        assert!(raw.contains(&format!("List-Unsubscribe: <https://link.fornax.test/u/{token}>")), "{raw}");
        assert!(!raw.contains("mailrust.com"), "the shared address stayed in the email:\n{raw}");
        // Counting goes by the email's token: it does not care which address was used.
        assert!(opened(&stand.store, &token).unwrap());
        assert_eq!(clicked(&stand.store, &token, 0).unwrap().as_deref(), Some("https://fornax.test/vin"));

        // The address broke: the next email uses the shared address again.
        stand.store.note_link_check("fornax.test", "link_fail_tls", true).unwrap();
        stand.lead("", "petr@site.test", "Petr");
        stand.store.with_conn(|conn| Ok(conn.execute("UPDATE campaign_sends SET queued_at = queued_at - 60", [])?)).unwrap();
        run_campaign(&stand.store, &stand.campaign()).await.unwrap();
        let (raw, token, html) = letter_to("petr@site.test");
        assert!(html.contains(&format!("https://mailrust.com/t/c/{token}/0")) && !raw.contains("link.fornax.test"), "{raw}");
    }
}
