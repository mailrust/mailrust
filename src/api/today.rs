// SPDX-License-Identifier: AGPL-3.0-only
//! The Today screen.
//!
//! The first thing you see when you open the mail. It answers not "what came in" but
//! "what should I do": what waits for a reply, where to go, what will come back, where
//! people are silent in reply to your email.
//!
//! The difference from the list is fundamental. The list shows a stream and invites you to
//! dig through it top to bottom. Here the stream is already sorted into tasks, and every
//! number is work you can see.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Serialize;

use super::{
    AppState, LangQuery, asset_version, current_user, page_context, remember_locale, render_error,
    resolve_locale,
};
use crate::i18n;

#[derive(Serialize)]
struct Card {
    id: i64,
    subject: String,
    sender: String,
    when: String,
    unread: bool,
    flagged: bool,
}

#[derive(Serialize)]
struct MeetingCard {
    id: i64,
    subject: String,
    who: String,
    when: String,
    /// The event is today: it is highlighted.
    today: bool,
}

#[derive(Serialize)]
struct WaitingCard {
    /// Where the row leads: to the email itself or to the follow-up list.
    href: String,
    subject: String,
    to: String,
    days: i64,
    /// "9 days": a number with the word in the right form.
    days_line: String,
}

/// How many days our email must sit without a reply before it is worth
/// a reminder, and after how many it is too late to remind.
const SILENT_FROM: i64 = 3;
const SILENT_UNTIL: i64 = 30;

/// How many tasks Today shows: the first by due date. The rest
/// are on their own screen.
const TASKS_SHOWN: usize = 6;

#[derive(Serialize)]
struct SnoozedCard {
    id: i64,
    subject: String,
    sender: String,
    when: String,
}

/// A bar of the day's email flow.
#[derive(Serialize)]
struct Bar {
    label: String,
    count: i64,
    unread: i64,
    /// The bar height as a percentage of the highest day.
    height: i64,
    unread_height: i64,
    today: bool,
}

#[derive(Serialize)]
struct BoxCard {
    id: i64,
    label: String,
    email: String,
    tone: i64,
    unread: i64,
    synced: String,
    error: String,
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<LangQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let locale = resolve_locale(&jar, &headers, &query);
    let ctx = page_context(locale, &jar);
    let jar = remember_locale(jar, &query, locale);

    match build(&state, &user, &ctx) {
        Ok(html) => (jar, Html(html)).into_response(),
        Err(e) => render_error(e),
    }
}

fn build(
    state: &AppState,
    user: &crate::store::users::User,
    ctx: &super::PageContext,
) -> anyhow::Result<String> {
    let store = &state.store;

    let needs_reply: Vec<Card> = store
        .needs_reply(user.id, 6)?
        .iter()
        .map(|m| Card {
            id: m.id,
            subject: subject_of(&m.subject, &ctx.dict),
            sender: sender_of(&m.from_name, &m.from_addr),
            when: crate::when::brief(m.list_at, &ctx.dict),
            unread: !m.flags.is_seen(),
            flagged: m.flags.has(crate::store::models::Flags::FLAGGED),
        })
        .collect();

    let meetings: Vec<MeetingCard> = store
        .upcoming_meetings(user.id, 4)?
        .iter()
        .map(|m| MeetingCard {
            id: m.id,
            subject: subject_of(&m.subject, &ctx.dict),
            who: sender_of(&m.from_name, &m.from_addr),
            when: crate::when::soon(m.starts_at, &ctx.dict),
            today: crate::when::same_day(m.starts_at, chrono::Utc::now().timestamp()),
        })
        .collect();

    // "Silent in reply" is built from two sources: follow-ups the person
    // set themselves whose date has passed, and emails that simply
    // got no reply for a long time. The first come first: they asked to be reminded.
    let now = chrono::Utc::now().timestamp();
    let overdue: Vec<WaitingCard> = store
        .open_followups(user.id)?
        .into_iter()
        .filter(|f| f.overdue)
        .map(|f| {
            let days = ((now - f.sent_at) / 86400).max(0);
            WaitingCard {
                href: "/mail?folder=waiting".to_string(),
                subject: subject_of(&f.subject, &ctx.dict),
                to: f.to_addr,
                days,
                days_line: i18n::plural(&ctx.dict, "count_days", days),
            }
        })
        .collect();
    let silent = store.waiting_answer(user.id, SILENT_FROM, SILENT_UNTIL, 5)?;
    // The number counts all such emails, not the five that fit in the block.
    let waiting_total =
        overdue.len() as i64 + store.waiting_answer_count(user.id, SILENT_FROM, SILENT_UNTIL)?;

    let waiting: Vec<WaitingCard> = overdue
        .into_iter()
        .chain(silent.iter().map(|w| WaitingCard {
            href: format!("/mail?folder=sent&id={}", w.id),
            subject: subject_of(&w.subject, &ctx.dict),
            to: w.to.clone(),
            days: w.days,
            days_line: i18n::plural(&ctx.dict, "count_days", w.days),
        }))
        .take(5)
        .collect();

    let snoozed: Vec<SnoozedCard> = store
        .snoozed(user.id, 5, 0)?
        .iter()
        .map(|m| SnoozedCard {
            id: m.id,
            subject: subject_of(&m.subject, &ctx.dict),
            sender: sender_of(&m.from_name, &m.from_addr),
            when: m
                .snoozed_until
                .map(|ts| crate::when::soon(ts, &ctx.dict))
                .unwrap_or_default(),
        })
        .collect();

    // The week's email flow. Bars are scaled to the highest day, not
    // to the absolute number: the ratio matters, not the scale.
    let load = store.week_load(user.id, 7)?;
    let peak = load.iter().map(|d| d.count).max().unwrap_or(0).max(1);
    let today_ts = chrono::Utc::now().timestamp();

    let bars: Vec<Bar> = load
        .iter()
        .map(|d| {
            Bar {
                label: crate::when::date_short(d.day, &ctx.dict),
                height: (d.count * 100 / peak).max(if d.count > 0 { 6 } else { 2 }),
                unread_height: (d.unread * 100 / peak).max(if d.unread > 0 { 6 } else { 0 }),
                count: d.count,
                unread: d.unread,
                today: crate::when::same_day(d.day, today_ts),
            }
        })
        .collect();

    let boxes: Vec<BoxCard> = store
        .boxes_health(user.id)?
        .iter()
        .map(|b| BoxCard {
            id: b.id,
            label: b.label.clone(),
            email: b.email.clone(),
            tone: super::shell::tone_of(b.id),
            unread: b.unread,
            synced: b
                .last_sync_at
                .map(|ts| crate::when::brief(ts, &ctx.dict))
                .unwrap_or_default(),
            error: b.error.clone().unwrap_or_default(),
        })
        .collect();

    let (today_total, today_unread) = store.today_counts(user.id)?;
    let now = chrono::Utc::now().timestamp();
    let tasks = store.tasks(user.id, false, crate::store::tasks::OPEN_MAX)?;

    let template = state.templates.get_template("today.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "today"),
        today_date => crate::when::date_long(chrono::Utc::now().timestamp(), &ctx.dict),
        needs_reply => needs_reply,
        needs_reply_total => store.needs_reply(user.id, 999)?.len() as i64,
        meetings => meetings,
        waiting => waiting,
        waiting_total => waiting_total,
        snoozed => snoozed,
        snoozed_total => store.count_snoozed(user.id)?,
        bars => bars,
        boxes => boxes,
        today_total => today_total,
        today_unread => today_unread,
        // Tasks: the first by due date, overdue and nearest.
        tasks => tasks.iter().take(TASKS_SHOWN).map(|task| super::tasks::view(task, now, &ctx.dict, false)).collect::<Vec<_>>(),
        tasks_total => tasks.len(),
        // Whether the assistant is connected: without a key its button is not here.
        assist_on => store.assistant_ready(user.id),
    })?)
}

fn sender_of(name: &str, addr: &str) -> String {
    if name.trim().is_empty() {
        addr.to_string()
    } else {
        name.to_string()
    }
}

fn subject_of(subject: &str, dict: &std::collections::HashMap<String, String>) -> String {
    if subject.trim().is_empty() {
        dict.get("no_subject").cloned().unwrap_or_else(|| "—".into())
    } else {
        subject.to_string()
    }
}
