// SPDX-License-Identifier: AGPL-3.0-only
//! Meeting booking: the guest page and the booking page settings.
//!
//! A guest is not one of ours: they come by a link, see free slots in
//! their own hours, pick one and name themselves. The meeting goes into the owner's
//! calendar, the guest gets an invitation, the owner an email in "Inbox".
//! If they came by a link from a campaign email, the campaign recognises its recipient:
//! they replied, and replied by agreeing to talk.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use chrono::{DateTime, Datelike, NaiveDate, Offset, Utc};
use chrono_tz::Tz;
use serde::Deserialize;

use super::{AppState, asset_version, current_user, page_context, render_error, urlencode};
use crate::store::booking::{Booking, HOURLY_MAX, NewBooking, Page, PageEdit};
use crate::store::outreach::Prospect;
use crate::store::users::Account;
use crate::when::Dict;

/// How many days with slots we show at once: two weeks are visible without paging.
const DAYS_SHOWN: usize = 14;

/// How many times in ten minutes one visitor may submit the form.
const TRY_LIMIT: u32 = 10;
const TRY_WINDOW: i64 = 600;

fn may_try(who: &str, now: i64) -> bool {
    static HITS: OnceLock<Mutex<HashMap<String, (i64, u32)>>> = OnceLock::new();
    let Ok(mut hits) = HITS.get_or_init(Default::default).lock() else {
        return true;
    };
    if hits.len() > 10_000 {
        hits.retain(|_, (since, _)| now - *since < TRY_WINDOW);
    }
    let entry = hits.entry(who.to_string()).or_insert((now, 0));
    if now - entry.0 >= TRY_WINDOW {
        *entry = (now, 0);
    }
    entry.1 += 1;
    entry.1 <= TRY_LIMIT
}

// ── Time in words ───────────────────────────────────────────────────────

fn local(at: i64, zone: Tz) -> Option<DateTime<Tz>> {
    DateTime::<Utc>::from_timestamp(at, 0).map(|moment| moment.with_timezone(&zone))
}

fn listed(dict: &Dict, key: &str, index: usize) -> String {
    dict.get(key).and_then(|all| all.split(',').nth(index)).unwrap_or_default().trim().to_string()
}

/// A day in short: "Thu, 15 Oct".
fn day_short(day: NaiveDate, dict: &Dict) -> String {
    format!("{}, {} {}", listed(dict, "weekdays_short", day.weekday().num_days_from_monday() as usize), crate::when::day_of_month(dict, day.day()), listed(dict, "months_short", day.month0() as usize))
}

/// A day in full: "Thursday, 15 October".
fn day_long(day: NaiveDate, dict: &Dict) -> String {
    let weekday = dict.get(&format!("weekday_{}", day.weekday().num_days_from_monday())).cloned().unwrap_or_default();
    let weekday = crate::when::weekday_inline(dict, &weekday);
    format!("{weekday}, {} {}", crate::when::day_of_month(dict, day.day()), listed(dict, "months_full", day.month0() as usize))
}

fn clock(at: i64, zone: Tz) -> String {
    local(at, zone).map(|moment| moment.format("%H:%M").to_string()).unwrap_or_default()
}

/// A zone in words: "Europe/Berlin, UTC+02:00", the offset on the meeting day.
fn zone_words(zone: Tz, at: i64) -> String {
    let seconds = local(at, zone).map(|moment| moment.offset().fix().local_minus_utc()).unwrap_or(0);
    let (sign, minutes) = if seconds < 0 { ('−', -seconds / 60) } else { ('+', seconds / 60) };
    format!("{}, UTC{sign}{:02}:{:02}", zone.name(), minutes / 60, minutes % 60)
}

/// When the meeting is, in one line for the email and the page.
fn when_words(starts_at: i64, ends_at: i64, zone: Tz, dict: &Dict) -> String {
    let day = local(starts_at, zone).map(|moment| moment.date_naive()).unwrap_or_default();
    format!("{}, {}–{} ({})", day_long(day, dict), clock(starts_at, zone), clock(ends_at, zone), zone_words(zone, starts_at))
}

// ── The guest page ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Default)]
pub struct MeetQuery {
    /// The day whose slots to show: `2026-10-15`.
    pub day: Option<String>,
    /// From which day to show the strip of days.
    pub from: Option<String>,
    /// The chosen slot: the start of the meeting.
    #[serde(default, deserialize_with = "super::maybe")]
    pub at: Option<i64>,
    /// The campaign email's token: the booking recognises the recipient by it.
    pub p: Option<String>,
    /// Just booked.
    pub new: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct MeetForm {
    #[serde(default, deserialize_with = "super::or_zero")]
    pub start: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub p: String,
    /// A field not for people: only a robot fills it in.
    #[serde(default)]
    pub website: String,
}

fn locale_of(lang: &str) -> &'static str {
    crate::i18n::available().into_iter().map(|(code, _)| code).find(|code| *code == lang).unwrap_or(crate::i18n::FALLBACK)
}

/// An email token: thirty-two hex characters and nothing else:
/// it travels in the address and comes back into it.
fn clean_mark(raw: &str) -> String {
    let mark = raw.trim();
    if mark.len() == 32 && mark.chars().all(|c| c.is_ascii_hexdigit()) { mark.to_lowercase() } else { String::new() }
}

/// The page address with parameters; empty ones are not written.
fn link(slug: &str, pairs: &[(&str, String)]) -> String {
    let query: Vec<String> = pairs.iter().filter(|(_, value)| !value.is_empty()).map(|(key, value)| format!("{key}={}", urlencode(value))).collect();
    if query.is_empty() { format!("/meet/{slug}") } else { format!("/meet/{slug}?{}", query.join("&")) }
}

/// The zone in which the guest sees the time: their own if the browser
/// named it, otherwise the owner's. The second value says whether it is their own.
fn guest_zone(jar: &CookieJar, page: &Page) -> (Tz, bool) {
    match jar.get(crate::when::ZONE_COOKIE).and_then(|cookie| crate::when::parse_zone(cookie.value())) {
        Some(zone) => (zone, true),
        None => (page.zone(), false),
    }
}

/// The mailbox the page sends invitations from, if there is one and the owner
/// may still send from it. Without it there is nowhere to book.
fn box_of(state: &AppState, page: &Page) -> Option<Account> {
    let id = page.account_id?;
    if !state.store.may_write(page.user_id, id).unwrap_or(false) {
        return None;
    }
    state.store.list_accounts(page.user_id).ok()?.into_iter().find(|account| account.id == id)
}

/// The page's free slots, as starts, in order.
async fn free(state: &AppState, page: &Page) -> anyhow::Result<Vec<i64>> {
    let now = Utc::now().timestamp();
    let hours = page.hours();
    let until = now + (hours.horizon_days + 2) * 86_400;
    // Meeting recurrences are counted in the owner's zone: "every Tuesday at ten"
    // is their ten, whatever the guest's zone.
    let (store, user, zone) = (state.store.clone(), page.user_id, page.zone());
    let busy = crate::when::scope(Some(zone), async move { store.busy_between(user, now, until) }).await?;
    Ok(crate::booking::slots(&hours, zone, &busy, now))
}

/// The campaign recipient by the email token, if the email belongs to the same person
/// whose page this is.
fn prospect_of(state: &AppState, page: &Page, mark: &str) -> Option<Prospect> {
    if mark.is_empty() {
        return None;
    }
    let send = state.store.send_by_token(mark).ok()??;
    if send.user_id != page.user_id {
        return None;
    }
    state.store.prospect(send.prospect_id).ok()?
}

/// Draws the guest page in one of its states: `pick` chooses a slot,
/// `form` asks who is booking, `mine` shows the booking and its cancellation, `cancelled`,
/// `closed`, `unknown`.
fn show(state: &AppState, jar: &CookieJar, page: Option<&Page>, host: &str, stage: &str, status: StatusCode, extra: minijinja::Value) -> Response {
    let locale = page.map(|page| locale_of(&page.lang)).unwrap_or(crate::i18n::FALLBACK);
    let ctx = page_context(locale, jar);
    let rendered = state.templates.get_template("meet.html").and_then(|template| {
        template.render(minijinja::context! {
            t => ctx.dict.clone(),
            locale => ctx.locale,
            asset_version => asset_version(),
            look => ctx.look,
            stage => stage,
            slug => page.map(|page| page.slug.clone()).unwrap_or_default(),
            title => page.map(|page| page.title.clone()).unwrap_or_default(),
            note => page.map(|page| page.note.clone()).unwrap_or_default(),
            location => page.map(|page| page.location.clone()).unwrap_or_default(),
            minutes => page.map(|page| page.minutes).unwrap_or(0),
            host => host,
            ..extra
        })
    });
    match rendered {
        Ok(html) => (status, Html(html)).into_response(),
        Err(e) => render_error(e.into()),
    }
}

fn unknown(state: &AppState, jar: &CookieJar) -> Response {
    show(state, jar, None, "", "unknown", StatusCode::NOT_FOUND, minijinja::context! {})
}

/// Choosing a slot: the strip of days and the slots of the chosen day.
#[allow(clippy::too_many_arguments)]
fn pick(state: &AppState, jar: &CookieJar, page: &Page, host: &str, free: &[i64], query: &MeetQuery, mark: &str, trouble: &str, status: StatusCode) -> Response {
    let (zone, own) = guest_zone(jar, page);
    let dict = crate::i18n::dictionary(locale_of(&page.lang));
    let days = crate::booking::by_day(free, zone);
    let parse = |raw: &Option<String>| raw.as_deref().and_then(|raw| NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d").ok());

    // From which day we show: from the named one, and without it from the first free one.
    let from = parse(&query.from);
    let start = from.and_then(|from| days.iter().position(|(day, _)| *day >= from)).unwrap_or(0);
    let shown = &days[start.min(days.len())..(start + DAYS_SHOWN).min(days.len())];
    let chosen = parse(&query.day).filter(|day| shown.iter().any(|(known, _)| known == day)).or_else(|| shown.first().map(|(day, _)| *day));
    let keep_from = from.map(|day| day.to_string()).unwrap_or_default();

    let strip: Vec<minijinja::Value> = shown
        .iter()
        .map(|(day, list)| {
            minijinja::context! {
                label => day_short(*day, &dict),
                count => list.len(),
                on => Some(*day) == chosen,
                url => link(&page.slug, &[("day", day.to_string()), ("from", keep_from.clone()), ("p", mark.to_string())]),
            }
        })
        .collect();
    let slots: Vec<minijinja::Value> = shown
        .iter()
        .find(|(day, _)| Some(*day) == chosen)
        .map(|(_, list)| list.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|at| minijinja::context! { at => at, label => clock(*at, zone), url => link(&page.slug, &[("at", at.to_string()), ("p", mark.to_string())]) })
        .collect();
    // Paging: earlier if we did not start on the first day, later if there are more days.
    let earlier = (start > 0).then(|| link(&page.slug, &[("from", days[start.saturating_sub(DAYS_SHOWN)].0.to_string()), ("p", mark.to_string())]));
    let later = days.get(start + DAYS_SHOWN).map(|(day, _)| link(&page.slug, &[("from", day.to_string()), ("p", mark.to_string())]));

    show(
        state,
        jar,
        Some(page),
        host,
        "pick",
        status,
        minijinja::context! {
            days => strip,
            slots => slots,
            day_name => chosen.map(|day| day_long(day, &dict)).unwrap_or_default(),
            zone_name => zone_words(zone, free.first().copied().unwrap_or_else(|| Utc::now().timestamp())),
            zone_own => own,
            earlier => earlier.unwrap_or_default(),
            later => later.unwrap_or_default(),
            trouble => trouble,
        },
    )
}

/// A slot is chosen: who is booking.
#[allow(clippy::too_many_arguments)]
fn ask(state: &AppState, jar: &CookieJar, page: &Page, host: &str, at: i64, mark: &str, typed: &MeetForm, trouble: &str, status: StatusCode) -> Response {
    let (zone, _) = guest_zone(jar, page);
    let dict = crate::i18n::dictionary(locale_of(&page.lang));
    // We recognise the campaign recipient by the email token: the name and address are already known.
    let known = prospect_of(state, page, mark);
    let name = if typed.name.trim().is_empty() { known.as_ref().map(|p| p.name.clone()).unwrap_or_default() } else { typed.name.clone() };
    let email = if typed.email.trim().is_empty() { known.as_ref().map(|p| p.email.clone()).unwrap_or_default() } else { typed.email.clone() };
    show(
        state,
        jar,
        Some(page),
        host,
        "form",
        status,
        minijinja::context! {
            at => at,
            when => when_words(at, at + page.minutes * 60, zone, &dict),
            back => link(&page.slug, &[("p", mark.to_string())]),
            mark => mark,
            name => name,
            email => email,
            said => typed.note.clone(),
            trouble => trouble,
        },
    )
}

pub async fn page(State(state): State<AppState>, jar: CookieJar, Path(slug): Path<String>, Query(query): Query<MeetQuery>) -> Response {
    let Ok(Some(page)) = state.store.booking_page_by_slug(&slug) else {
        return unknown(&state, &jar);
    };
    let Some(account) = box_of(&state, &page).filter(|_| page.active) else {
        return show(&state, &jar, Some(&page), "", "closed", StatusCode::OK, minijinja::context! {});
    };
    let free = match free(&state, &page).await {
        Ok(free) => free,
        Err(e) => return render_error(e),
    };
    let mark = clean_mark(query.p.as_deref().unwrap_or_default());
    match query.at {
        Some(at) if free.contains(&at) => ask(&state, &jar, &page, &account.label, at, &mark, &MeetForm::default(), "", StatusCode::OK),
        // A slot that no longer exists: while the guest was thinking, it was taken.
        Some(_) => pick(&state, &jar, &page, &account.label, &free, &query, &mark, &crate::i18n::dictionary(locale_of(&page.lang)).get("meet_taken").cloned().unwrap_or_default(), StatusCode::OK),
        None => pick(&state, &jar, &page, &account.label, &free, &query, &mark, "", StatusCode::OK),
    }
}

pub async fn book(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(slug): Path<String>,
    axum::Form(form): axum::Form<MeetForm>,
) -> Response {
    let Ok(Some(page)) = state.store.booking_page_by_slug(&slug) else {
        return unknown(&state, &jar);
    };
    let Some(account) = box_of(&state, &page).filter(|_| page.active) else {
        return show(&state, &jar, Some(&page), "", "closed", StatusCode::FORBIDDEN, minijinja::context! {});
    };
    let dict = crate::i18n::dictionary(locale_of(&page.lang));
    let word = |key: &str| dict.get(key).cloned().unwrap_or_default();
    let mark = clean_mark(&form.p);
    let host = account.label.clone();

    // A robot filled in a field a person does not see: we answer as for
    // an unknown page: there is nothing to hint to it.
    if !form.website.trim().is_empty() {
        return unknown(&state, &jar);
    }
    let now = Utc::now().timestamp();
    let ip = super::client_ip(&headers);
    if !may_try(&format!("{ip}/{}", page.slug), now) || state.store.bookings_last_hour(page.id).unwrap_or(0) >= HOURLY_MAX {
        return ask(&state, &jar, &page, &host, form.start, &mark, &form, &word("meet_slow"), StatusCode::TOO_MANY_REQUESTS);
    }

    let free = match free(&state, &page).await {
        Ok(free) => free,
        Err(e) => return render_error(e),
    };
    if !free.contains(&form.start) {
        return pick(&state, &jar, &page, &host, &free, &MeetQuery::default(), &mark, &word("meet_taken"), StatusCode::CONFLICT);
    }

    let name: String = form.name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
    let email = form.email.trim().to_lowercase();
    let note: String = form.note.trim().chars().take(1000).collect();
    let address_ok = email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email.split_once('@').is_some_and(|(user, host)| !user.is_empty() && host.contains('.') && !host.starts_with('.') && !host.ends_with('.'));
    if name.is_empty() || !address_ok {
        let trouble = word(if name.is_empty() { "meet_no_name" } else { "meet_bad_email" });
        return ask(&state, &jar, &page, &host, form.start, &mark, &form, &trouble, StatusCode::BAD_REQUEST);
    }

    let prospect = prospect_of(&state, &page, &mark);
    let (starts_at, ends_at) = (form.start, form.start + page.minutes * 60);
    let uid = format!("{}@mailrust", uuid::Uuid::new_v4());
    let secret = match crate::store::outreach::new_token() {
        Ok(secret) => secret,
        Err(e) => return render_error(e),
    };
    let new = NewBooking {
        name: name.clone(),
        email: email.clone(),
        note: note.clone(),
        starts_at,
        ends_at,
        prospect_id: prospect.as_ref().map(|p| p.id),
        event_uid: uid.clone(),
        cancel_token: secret.clone(),
    };
    // Two people picked one slot in the same second: the second learns about it here.
    if state.store.add_booking(&page, &new).is_err() {
        return pick(&state, &jar, &page, &host, &free, &MeetQuery::default(), &mark, &word("meet_taken"), StatusCode::CONFLICT);
    }

    let (zone, _) = guest_zone(&jar, &page);
    if let Err(e) = confirm(&state, &page, &account, &new, zone, &dict) {
        tracing::warn!("booking '{}': invitation not sent: {e:#}", page.title);
    }
    if let Some(prospect) = &prospect {
        if let Err(e) = crate::outreach::booked(&state.store, prospect, starts_at) {
            tracing::warn!("booking: campaign prospect not marked: {e:#}");
        }
    }
    tell_owner(&state, &page, &account, "meet_new_subject", &new);
    tracing::info!("booking '{}': {} at {}", page.title, email, starts_at);

    Redirect::to(&format!("/meet/cancel/{secret}?new=1")).into_response()
}

/// Puts the meeting in the owner's calendar and sends the guest an invitation.
fn confirm(state: &AppState, page: &Page, account: &Account, new: &NewBooking, zone: Tz, dict: &Dict) -> anyhow::Result<()> {
    let word = |key: &str| dict.get(key).cloned().unwrap_or_default();
    let summary = format!("{} — {}", page.title, new.name);
    let cancel = format!("{}/meet/cancel/{}", crate::outreach::public_base(), new.cancel_token);
    // The invitation to the guest holds only the owner's words: the meeting title and
    // place. The name and note were typed by the visitor, and the "guest" address they could
    // give as someone else's: sending someone else's text to a stranger from the owner's mailbox is not allowed.
    let meeting = crate::ics::NewMeeting {
        summary: page.title.clone(),
        location: page.location.clone(),
        description: String::new(),
        starts_at: new.starts_at,
        ends_at: new.ends_at,
        organizer: account.email.clone(),
        attendees: vec![new.email.clone()],
    };
    let body = crate::ics::invitation(&meeting, &new.event_uid);

    let invite = crate::ics::Invite {
        summary: summary.clone(),
        description: new.note.clone(),
        location: page.location.clone(),
        organizer: account.email.clone(),
        starts_at: Some(new.starts_at),
        ends_at: Some(new.ends_at),
        method: "REQUEST".into(),
        uid: new.event_uid.clone(),
        ..Default::default()
    };
    state.store.upsert_event(page.user_id, None, &invite)?;
    state.store.set_event_answer(page.user_id, &new.event_uid, "yes").ok();
    state.store.set_event_attendees(page.user_id, &new.event_uid, std::slice::from_ref(&new.email)).ok();

    let mut text = format!("{}\n\n{}", page.title, when_words(new.starts_at, new.ends_at, zone, dict));
    if !page.location.is_empty() {
        text.push_str(&format!("\n{} {}", word("invite_where"), page.location));
    }
    text.push_str(&format!("\n\n{} {cancel}", word("meet_mail_cancel")));

    let outgoing = crate::smtp::Outgoing {
        from_name: account.label.clone(),
        from_addr: account.email.clone(),
        to: vec![new.email.clone()],
        subject: format!("{} {}", word("meet_mail_subject"), page.title),
        text,
        attachments: vec![crate::smtp::OutgoingFile {
            name: "invite.ics".into(),
            mime: "text/calendar; method=REQUEST; charset=utf-8".into(),
            bytes: body.into_bytes(),
        }],
        ..Default::default()
    };
    let prepared = crate::smtp::build(&outgoing)?;
    let queued = state.store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: page.user_id,
        account_id: account.id,
        subject: outgoing.subject.clone(),
        recipients: prepared.recipients.clone(),
        raw: prepared.raw.clone(),
        message_id: prepared.message_id.clone(),
        send_at: Utc::now().timestamp(),
    })?;
    // The email was not written by the editor: in the outbox it has no "back to editing".
    state.store.set_mail_kind(queued, "auto")?;
    Ok(())
}

/// An email to the owner's "Inbox": booked or cancelled (`subject` is
/// the subject word). It is put there by itself, without sending, and apart from the request:
/// the guest does not wait for it.
fn tell_owner(state: &AppState, page: &Page, account: &Account, subject: &'static str, new: &NewBooking) {
    let (state, page, account, new) = (state.clone(), page.clone(), account.clone(), new.clone());
    tokio::spawn(async move {
        let dict = crate::i18n::dictionary(state.store.locale_of(page.user_id));
        let word = |key: &str| dict.get(key).cloned().unwrap_or_default();
        let when = when_words(new.starts_at, new.ends_at, page.zone(), &dict);
        let subject = format!("{} {} — {}", word(subject), new.name, page.title);
        let mut text = format!("{}\n{} <{}>\n{when}", page.title, new.name, new.email);
        if !new.note.is_empty() {
            text.push_str(&format!("\n\n{}", new.note));
        }
        text.push_str(&format!("\n\n{}/calendar", crate::outreach::public_base()));
        let escape = |raw: &str| raw.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let html = format!(
            "<div style=\"font-family:-apple-system,'Segoe UI',Helvetica,Arial,sans-serif;font-size:14px;line-height:1.45;color:#111113;background:#ffffff;max-width:560px;padding:16px\">{}</div>",
            escape(&text).replace('\n', "<br>")
        );
        let done: anyhow::Result<()> = async {
            let raw = crate::smtp::build_notice("mailrust", &account.email, &subject, &text, &html, "booking")?;
            let config = crate::mailops::imap_config(&state.store, &state.key, &account)?;
            let mut session = state.imap.acquire(account.id).await;
            let path = crate::mailops::ensure_folder(&state.store, &mut session, &config, &account, crate::store::models::FolderRole::Inbox).await?;
            session.append_as(&config, &path, &raw, "()", None).await
        }
        .await;
        if let Err(e) = done {
            tracing::warn!("booking: email to the owner not saved: {e:#}");
        }
    });
}

// ── The guest's booking and its cancellation ────────────────────────────

/// The guest's booking page: when the meeting is, and a "cancel" button.
fn mine(state: &AppState, jar: &CookieJar, booking: &Booking, token: &str, fresh: bool) -> Response {
    let page = booking.page_id.and_then(|id| state.store.booking_page(booking.user_id, id).ok().flatten());
    let zone = jar
        .get(crate::when::ZONE_COOKIE)
        .and_then(|cookie| crate::when::parse_zone(cookie.value()))
        .or_else(|| page.as_ref().map(Page::zone))
        .unwrap_or(chrono_tz::UTC);
    let dict = crate::i18n::dictionary(page.as_ref().map(|page| locale_of(&page.lang)).unwrap_or(crate::i18n::FALLBACK));
    let stage = if booking.cancelled_at.is_some() { "cancelled" } else { "mine" };
    show(
        state,
        jar,
        page.as_ref(),
        "",
        stage,
        StatusCode::OK,
        minijinja::context! {
            token => token,
            when => when_words(booking.starts_at, booking.ends_at, zone, &dict),
            email => booking.email.clone(),
            fresh => fresh,
            past => booking.starts_at <= Utc::now().timestamp(),
            again => page.as_ref().filter(|page| page.active).map(|page| link(&page.slug, &[])).unwrap_or_default(),
        },
    )
}

pub async fn mine_page(State(state): State<AppState>, jar: CookieJar, Path(token): Path<String>, Query(query): Query<MeetQuery>) -> Response {
    match state.store.booking_by_cancel(&token) {
        Ok(Some(booking)) => mine(&state, &jar, &booking, &token, query.new.is_some()),
        _ => unknown(&state, &jar),
    }
}

pub async fn cancel(State(state): State<AppState>, jar: CookieJar, Path(token): Path<String>) -> Response {
    let Ok(Some(booking)) = state.store.booking_by_cancel(&token) else {
        return unknown(&state, &jar);
    };
    // A past meeting is not cancelled; a cancelled one is not cancelled twice either.
    if booking.cancelled_at.is_none() && booking.starts_at > Utc::now().timestamp() && state.store.cancel_booking(booking.id).unwrap_or(false) {
        if let Err(e) = unbook(&state, &booking).await {
            tracing::warn!("booking: cancellation incomplete: {e:#}");
        }
    }
    Redirect::to(&format!("/meet/cancel/{token}")).into_response()
}

/// The guest cancelled the booking: the meeting in the owner's calendar is cancelled, the guest
/// gets a cancellation for their calendar, the owner an email, the campaign an entry
/// in the recipient's log.
async fn unbook(state: &AppState, booking: &Booking) -> anyhow::Result<()> {
    if let Some(event) = state.store.event_id_by_uid(booking.user_id, &booking.event_uid)? {
        super::calendar::cancel_meeting(state, booking.user_id, event).await?;
    }
    if let Some(prospect) = booking.prospect_id {
        state.store.log_event(prospect, "unbooked", &booking.starts_at.to_string())?;
    }
    let page = booking.page_id.and_then(|id| state.store.booking_page(booking.user_id, id).ok().flatten());
    if let Some((page, account)) = page.and_then(|page| box_of(state, &page).map(|account| (page, account))) {
        let new = NewBooking {
            name: booking.name.clone(),
            email: booking.email.clone(),
            note: String::new(),
            starts_at: booking.starts_at,
            ends_at: booking.ends_at,
            prospect_id: booking.prospect_id,
            event_uid: booking.event_uid.clone(),
            cancel_token: String::new(),
        };
        tell_owner(state, &page, &account, "meet_gone_subject", &new);
    }
    Ok(())
}

// ── Page settings ───────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Default)]
pub struct PageForm {
    /// `save` creates or edits, `drop` removes.
    #[serde(default)]
    pub action: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub id: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub minutes: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub account_id: i64,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub timezone: String,
    /// Weekdays as checkboxes: one value for each ticked one.
    #[serde(default)]
    pub day: Vec<String>,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub from_hour: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub to_hour: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub gap_minutes: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub notice_hours: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub horizon_days: i64,
    #[serde(default)]
    pub active: Option<String>,
}

pub async fn save(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum_extra::extract::Form(form): axum_extra::extract::Form<PageForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let back = |pair: &str| Redirect::to(&format!("/calendar?view=booking{pair}")).into_response();

    let done = match form.action.as_str() {
        "drop" => state.store.drop_booking_page(user.id, form.id).map(|_| ()),
        _ => {
            let edit = PageEdit {
                title: form.title.clone(),
                note: form.note.clone(),
                slug: form.slug.clone(),
                minutes: form.minutes,
                account_id: form.account_id,
                location: form.location.clone(),
                // No zone chosen: take the one the person is sitting in now.
                timezone: if form.timezone.trim().is_empty() { crate::when::zone_name() } else { form.timezone.clone() },
                days: crate::booking::parse_days(&form.day.join("")),
                from_hour: form.from_hour,
                to_hour: form.to_hour,
                gap_minutes: form.gap_minutes,
                notice_hours: form.notice_hours,
                horizon_days: if form.horizon_days > 0 { form.horizon_days } else { 14 },
                active: form.active.is_some(),
            };
            // The page speaks the language of whoever created it: the one
            // they work in now, like a campaign.
            let locale = super::resolve_locale(&jar, &headers, &super::LangQuery::default());
            state.store.save_booking_page(user.id, form.id, &edit, locale).map(|_| ())
        }
    };
    match done {
        Ok(()) => back(""),
        Err(e) => back(&format!("&failed={}", urlencode(&super::explain(&e)))),
    }
}

/// Booking pages and upcoming bookings, for the calendar screen.
pub fn view(state: &AppState, user: &crate::store::users::User, ctx: &super::PageContext) -> anyhow::Result<minijinja::Value> {
    let store = &state.store;
    let base = crate::outreach::public_base();
    let now = Utc::now().timestamp();
    let pages: Vec<minijinja::Value> = store
        .booking_pages(user.id)?
        .into_iter()
        .map(|page| {
            let days: Vec<String> = page.days.iter().map(|day| listed(&ctx.dict, "weekdays_short", *day as usize - 1)).collect();
            minijinja::context! {
                id => page.id,
                title => page.title.clone(),
                note => page.note.clone(),
                slug => page.slug.clone(),
                url => format!("{base}/meet/{}", page.slug),
                minutes => page.minutes,
                account_id => page.account_id.unwrap_or(0),
                // The mailbox was disconnected or the right to send from it taken away: booking is closed.
                orphan => box_of(state, &page).is_none(),
                location => page.location.clone(),
                timezone => page.timezone.clone(),
                days => page.days.clone(),
                days_text => days.join(", "),
                from_hour => page.from_hour,
                to_hour => page.to_hour,
                gap_minutes => page.gap_minutes,
                notice_hours => page.notice_hours,
                horizon_days => page.horizon_days,
                active => page.active,
            }
        })
        .collect();
    let ahead: Vec<minijinja::Value> = store
        .bookings_ahead(user.id, now, 50)?
        .iter()
        .map(|booking| {
            minijinja::context! {
                name => booking.name.clone(),
                email => booking.email.clone(),
                note => booking.note.clone(),
                page => booking.page_title.clone(),
                // To the owner: briefly and in their hours: it is their calendar.
                when => crate::when::soon(booking.starts_at, &ctx.dict),
                thread_url => format!("/mail?q={}", urlencode(&booking.email)),
            }
        })
        .collect();
    let short = ctx.dict.get("meet_min").cloned().unwrap_or_default();
    Ok(minijinja::context! {
        pages => pages,
        ahead => ahead,
        minutes => crate::booking::MINUTES.iter().map(|minutes| minijinja::context! { value => minutes, label => format!("{minutes} {short}") }).collect::<Vec<_>>(),
        weekdays => (1..=7u32).map(|day| minijinja::context! { value => day, label => listed(&ctx.dict, "weekdays_short", day as usize - 1) }).collect::<Vec<_>>(),
    })
}
