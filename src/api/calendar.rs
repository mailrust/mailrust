// SPDX-License-Identifier: AGPL-3.0-only
//! The calendar: meetings by week.
//!
//! Invitations are parsed anyway and hang as a card above the email, but the answer to
//! the question "am I free on Tuesday" cannot be pulled out of mail: one has to
//! go through the correspondence for it. Here meetings are laid out by day.
//!
//! A week, not a month: a month answers "when was that", while work is done with
//! what is in the next few days. Switching goes a week forward and
//! back, and that is enough.

use anyhow::Context as _;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use chrono::{Datelike, TimeZone, Timelike};

use crate::when::Local;
use serde::Deserialize;

use super::{AppState, LangQuery, asset_version, current_user, page_context, render_error, resolve_locale};

#[derive(Deserialize, Default)]
pub struct CalendarQuery {
    #[serde(default)]
    pub lang: Option<String>,
    /// The shift in weeks from the current one: 0 is this one, -1 the previous.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub week: i64,
    /// Why a meeting was not created.
    #[serde(default)]
    pub failed: Option<String>,
    /// `month` is the month grid; anything else is the week.
    #[serde(default)]
    pub view: String,
    /// The shift in months from the current one, for the "month" view.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub month: i64,
    /// The result of the action, as a dictionary key.
    #[serde(default)]
    pub saved: Option<String>,
    /// A subscription address was just issued: show it, the only time.
    #[serde(default)]
    pub feed: Option<String>,
}

/// The calendar subscription for the screen: whether it exists, when it was created, whether it was
/// fetched, and the address itself if it was just issued.
fn feed_view(state: &AppState, user: &crate::store::users::User, ctx: &super::PageContext, query: &CalendarQuery) -> minijinja::Value {
    let held = state.store.calendar_feed(user.id).ok().flatten();
    minijinja::context! {
        on => held.is_some(),
        created => held.as_ref().map(|feed| crate::when::brief(feed.created_at, &ctx.dict)),
        fetched => held.as_ref().and_then(|feed| feed.fetched_at).map(|at| crate::when::brief(at, &ctx.dict)),
        // The full address lives in memory until the first showing; it is not in the database.
        fresh => query.feed.as_ref().and_then(|_| state.shown.take_feed(user.id)),
    }
}

/// The result of an action on the calendar screen: our own words come as a dictionary key.
fn said(text: Option<&str>, dict: &std::collections::HashMap<String, String>) -> String {
    text.map(|text| dict.get(text).cloned().unwrap_or_else(|| text.to_string())).unwrap_or_default()
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<CalendarQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: query.lang.clone() });
    let ctx = page_context(locale, &jar);

    match build(&state, &user, &ctx, &query) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

fn build(
    state: &AppState,
    user: &crate::store::users::User,
    ctx: &super::PageContext,
    query: &CalendarQuery,
) -> anyhow::Result<String> {
    let months = crate::i18n::months_full(&ctx.dict);

    // The week starts on Monday: that is how the working week is, and
    // the calendar here is for work.
    let today = Local::now().date_naive();
    let monday = today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64)
        + chrono::Duration::weeks(query.week);

    // The start of a day is local midnight, not "plus 24 hours from Monday":
    // in the week of a clock change a day lasts 23 or 25 hours, and day
    // boundaries computed by addition would slip by an hour.
    let midnight = |date: chrono::NaiveDate| -> i64 {
        Local
            .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .map(|t| t.timestamp())
            .unwrap_or_default()
    };

    // The month is a separate grid: it answers "which day is free" and
    // "when was that", while the week answers "what is ahead of me".
    if query.view == "month" {
        return build_month(state, user, ctx, query, today, &midnight);
    }
    // Meeting booking: booking pages and who has already booked.
    if query.view == "booking" {
        return build_booking(state, user, ctx, query);
    }

    let from = midnight(monday);
    let to = midnight(monday + chrono::Duration::days(7));

    let events = state.store.events_between(user.id, from, to)?;

    // One's own mailboxes: they show which meeting the person called.
    let own_addresses: Vec<String> = state
        .store
        .list_accounts(user.id)?
        .into_iter()
        .map(|a| a.email.to_lowercase())
        .collect();

    let mut days = Vec::with_capacity(7);
    for shift in 0..7 {
        let date = monday + chrono::Duration::days(shift);
        let day_from = midnight(date);
        let day_to = midnight(date + chrono::Duration::days(1));

        // A recurring meeting is one in the database, but there may be several in a week:
        // the rule is expanded here, for display.
        let mut rows: Vec<minijinja::Value> = Vec::new();
        for e in &events {
            for at in crate::recur::occurrences(e.starts_at, &e.rrule, day_from, day_to) {
                let start = Local.timestamp_opt(at, 0).single();
                // The end is shifted by as much as the start
                // shifted: all recurrences have the same duration.
                let ends_at = e.ends_at.map(|end| end + (at - e.starts_at));

                rows.push(minijinja::context! {
                    id => e.id,
                    message_id => e.message_id,
                    summary => if e.summary.trim().is_empty() {
                        ctx.dict.get("cal_no_title").cloned().unwrap_or_default()
                    } else {
                        e.summary.clone()
                    },
                    location => e.location,
                    organizer => e.organizer,
                    time => start
                        .map(|t| format!("{:02}:{:02}", t.hour(), t.minute()))
                        .unwrap_or_default(),
                    // The duration is shown only when it is known:
                    // a made-up hour is worse than nothing.
                    until => ends_at
                        .and_then(|at| Local.timestamp_opt(at, 0).single())
                        .map(|t| format!("{:02}:{:02}", t.hour(), t.minute()))
                        .unwrap_or_default(),
                    answer => e.answer.clone(),
                    cancelled => e.cancelled,
                    // One's own meeting can be cancelled; someone else's can only be answered.
                    own => own_addresses.contains(&e.organizer.to_lowercase()),
                    // A meeting with no email behind it can be removed completely.
                    loose => e.message_id.is_none(),
                    // A recurring meeting is marked: otherwise it is unclear
                    // why the same thing stands in the calendar every week.
                    repeats => !e.rrule.is_empty(),
                });
            }
        }

        days.push(minijinja::context! {
            number => date.day(),
            month => months.get(date.month0() as usize).cloned().unwrap_or_default(),
            weekday => ctx
                .dict
                .get(&format!("weekday_{}", date.weekday().num_days_from_monday()))
                .cloned()
                .unwrap_or_default(),
            today => date == today,
            // Past days are dimmed: they are not about planning.
            past => date < today,
            events => rows,
        });
    }

    // The week heading: "5–11 October", across months "28 September –
    // 4 October". The year is not written: the calendar is always about the near future.
    let sunday = monday + chrono::Duration::days(6);
    let month_of = |date: chrono::NaiveDate| months.get(date.month0() as usize).cloned().unwrap_or_default();
    let title = if monday.month() == sunday.month() {
        format!("{} — {} {}", crate::when::day_of_month(&ctx.dict, monday.day()), crate::when::day_of_month(&ctx.dict, sunday.day()), month_of(sunday))
    } else {
        format!("{} {} — {} {}", crate::when::day_of_month(&ctx.dict, monday.day()), month_of(monday), crate::when::day_of_month(&ctx.dict, sunday.day()), month_of(sunday))
    };

    let template = state.templates.get_template("calendar.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "calendar"),
        days => days,
        week => query.week,
        view => "week",
        title => title,
        count => events.len(),
        feed => feed_view(state, user, ctx, query),
        // The meeting was not created: the reason. Our own reasons come as a dictionary
        // key, foreign ones as they are.
        failed => said(query.failed.as_deref(), &ctx.dict),
        saved => said(query.saved.as_deref().filter(|key| ctx.dict.contains_key(*key)), &ctx.dict),
    })?)
}

/// The "booking" view: the person's booking pages and upcoming bookings.
fn build_booking(state: &AppState, user: &crate::store::users::User, ctx: &super::PageContext, query: &CalendarQuery) -> anyhow::Result<String> {
    // A new page's zone is one's own, from the browser; earlier ones keep the one set.
    let own = crate::when::zone_name();
    let template = state.templates.get_template("calendar.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "calendar"),
        view => "booking",
        week => 0,
        month => 0,
        title => "",
        booking => super::booking::view(state, user, ctx)?,
        zones => super::outreach::zones(&own),
        zone_own => own,
        feed => feed_view(state, user, ctx, query),
        failed => said(query.failed.as_deref(), &ctx.dict),
        saved => said(query.saved.as_deref().filter(|key| ctx.dict.contains_key(*key)), &ctx.dict),
    })?)
}

/// How many meetings we show in a month cell in words; the rest as a number.
const MONTH_CELL: usize = 3;

/// The first day of the month `shift` months away.
fn shift_months(first: chrono::NaiveDate, shift: i64) -> chrono::NaiveDate {
    let months = first.year() as i64 * 12 + first.month0() as i64 + shift;
    chrono::NaiveDate::from_ymd_opt(months.div_euclid(12) as i32, months.rem_euclid(12) as u32 + 1, 1)
        .unwrap_or(first)
}

/// The month as a grid: weeks as rows, a cell has the date and the first meetings of the day.
///
/// A cell leads to the week of that day: there the meetings are in full, with everything that can be
/// done with them. The month itself only shows.
fn build_month(
    state: &AppState,
    user: &crate::store::users::User,
    ctx: &super::PageContext,
    query: &CalendarQuery,
    today: chrono::NaiveDate,
    midnight: &dyn Fn(chrono::NaiveDate) -> i64,
) -> anyhow::Result<String> {
    let dict = &ctx.dict;
    let to_monday = |date: chrono::NaiveDate| date - chrono::Duration::days(date.weekday().num_days_from_monday() as i64);

    let first = shift_months(today.with_day(1).unwrap_or(today), query.month);
    let next = shift_months(first, 1);
    let grid_start = to_monday(first);
    // As many weeks as the month takes: five, less often four or six.
    let cells = ((first - grid_start).num_days() + (next - first).num_days() + 6) / 7 * 7;

    let events = state.store.events_between(user.id, midnight(grid_start), midnight(grid_start + chrono::Duration::days(cells)))?;
    let this_monday = to_monday(today);

    let mut days = Vec::with_capacity(cells as usize);
    let mut in_month = 0usize;
    for shift in 0..cells {
        let date = grid_start + chrono::Duration::days(shift);
        let day_from = midnight(date);
        let day_to = midnight(date + chrono::Duration::days(1));

        let mut rows: Vec<(i64, minijinja::Value)> = Vec::new();
        for e in &events {
            for at in crate::recur::occurrences(e.starts_at, &e.rrule, day_from, day_to) {
                let time = Local
                    .timestamp_opt(at, 0)
                    .single()
                    .map(|t| format!("{:02}:{:02}", t.hour(), t.minute()))
                    .unwrap_or_default();
                rows.push((at, minijinja::context! {
                    time => time,
                    summary => if e.summary.trim().is_empty() {
                        dict.get("cal_no_title").cloned().unwrap_or_default()
                    } else {
                        e.summary.clone()
                    },
                    cancelled => e.cancelled,
                }));
            }
        }
        rows.sort_by_key(|(at, _)| *at);

        let inside = date.month() == first.month();
        if inside {
            in_month += rows.len();
        }
        let total = rows.len();

        days.push(minijinja::context! {
            number => date.day(),
            inside => inside,
            today => date == today,
            past => date < today,
            // The week of this day: where the cell leads.
            week => (to_monday(date) - this_monday).num_days() / 7,
            events => rows.into_iter().take(MONTH_CELL).map(|(_, row)| row).collect::<Vec<_>>(),
            more => total.saturating_sub(MONTH_CELL),
            count => total,
        });
    }

    let name = crate::i18n::split_names(dict, "months_name")
        .get(first.month0() as usize)
        .cloned()
        .unwrap_or_default();

    let template = state.templates.get_template("calendar.html")?;
    Ok(template.render(minijinja::context! {
        t => dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "calendar"),
        view => "month",
        month => query.month,
        week => 0,
        title => format!("{name} {}", first.year()),
        days => days,
        weekdays => crate::i18n::split_names(dict, "weekdays_short"),
        count => in_month,
        feed => feed_view(state, user, ctx, query),
        failed => said(query.failed.as_deref(), dict),
        saved => said(query.saved.as_deref().filter(|key| dict.contains_key(*key)), dict),
    })?)
}

/// A new meeting: invite people and record it for oneself.
#[derive(Debug, Deserialize)]
pub struct MeetingForm {
    pub account_id: i64,
    pub summary: String,
    /// The start in local time, as typed in the form.
    pub starts_at: String,
    /// An empty field is not a refusal of the whole form but "as usual": an hour.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub minutes: i64,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub description: String,
    /// Whom we invite: addresses separated by commas or new lines.
    #[serde(default)]
    pub attendees: String,
}

pub async fn create_meeting(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<MeetingForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match make_meeting(&state, &user, &form).await {
        Ok(count) => {
            tracing::info!("event '{}' created, invitations: {count}", form.summary);
            Redirect::to("/calendar").into_response()
        }
        Err(e) => {
            tracing::warn!("event not created: {e:#}");
            Redirect::to(&format!("/calendar?failed={}", super::urlencode(&super::explain(&e))))
                .into_response()
        }
    }
}

async fn make_meeting(
    state: &AppState,
    user: &crate::store::users::User,
    form: &MeetingForm,
) -> anyhow::Result<usize> {
    anyhow::ensure!(!form.summary.trim().is_empty(), crate::i18n::told("told_meeting_name"));

    // The time is typed in local time: we convert it to a timestamp; into the invitation
    // it goes in UTC, otherwise for an attendee from another zone the meeting would land
    // at the wrong hour.
    let naive = chrono::NaiveDateTime::parse_from_str(form.starts_at.trim(), "%Y-%m-%dT%H:%M")
        .context("cannot parse the start time")?;
    let starts_at = Local
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.timestamp())
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_bad_time")))?;

    let minutes = if form.minutes > 0 { form.minutes } else { 60 };

    let account = state
        .store
        .list_accounts(user.id)?
        .into_iter()
        .find(|a| a.id == form.account_id)
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_mailbox")))?;

    // Invitations leave in the mailbox's name: the right to send from it is needed.
    anyhow::ensure!(
        state.store.may_write(user.id, account.id)?,
        crate::i18n::told("told_no_rights")
    );

    let attendees: Vec<String> = form
        .attendees
        .split(['\n', ',', ';'])
        .map(|part| part.trim().to_string())
        .filter(|part| part.contains('@'))
        .collect();

    let meeting = crate::ics::NewMeeting {
        summary: form.summary.trim().to_string(),
        location: form.location.trim().to_string(),
        description: form.description.trim().to_string(),
        starts_at,
        ends_at: starts_at + minutes * 60,
        organizer: account.email.clone(),
        attendees: attendees.clone(),
    };

    let uid = format!("{}@mailrust", uuid::Uuid::new_v4());
    let body = crate::ics::invitation(&meeting, &uid);

    // We record the meeting for ourselves at once, without waiting for answers: it is already
    // scheduled, and it has a place in the organizer's calendar from this minute.
    let invite = crate::ics::Invite {
        summary: meeting.summary.clone(),
        location: meeting.location.clone(),
        organizer: account.email.clone(),
        starts_at: Some(meeting.starts_at),
        ends_at: Some(meeting.ends_at),
        method: "REQUEST".into(),
        uid: uid.clone(),
        ..Default::default()
    };
    state.store.upsert_event(user.id, None, &invite)?;
    state.store.set_event_answer(user.id, &uid, "yes").ok();
    // The attendees are remembered: the cancellation will go to them if the meeting is called off.
    state.store.set_event_attendees(user.id, &uid, &attendees).ok();

    if attendees.is_empty() {
        return Ok(0);
    }

    let outgoing = crate::smtp::Outgoing {
        from_name: account.label.clone(),
        from_addr: account.email.clone(),
        to: attendees.clone(),
        // The email's words are in the language of the one who invites: they are not written into the code.
        subject: format!("{} {}", crate::i18n::word("invite_subject"), meeting.summary),
        text: format!(
            "{}\n\n{}{}",
            meeting.summary,
            when_line(meeting.starts_at, meeting.ends_at),
            if meeting.location.is_empty() {
                String::new()
            } else {
                format!("\n{} {}", crate::i18n::word("invite_where"), meeting.location)
            }
        ),
        attachments: vec![crate::smtp::OutgoingFile {
            name: "invite.ics".into(),
            // The method in the type is mandatory: without it the calendar on the other side
            // treats the attachment as just a file and will not show answer buttons.
            mime: "text/calendar; method=REQUEST; charset=utf-8".into(),
            bytes: body.into_bytes(),
        }],
        ..Default::default()
    };

    let prepared = crate::smtp::build(&outgoing)?;

    state.store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: user.id,
        account_id: account.id,
        subject: outgoing.subject.clone(),
        recipients: prepared.recipients.clone(),
        raw: prepared.raw.clone(),
        message_id: prepared.message_id.clone(),
        send_at: chrono::Utc::now().timestamp(),
    })?;

    Ok(attendees.len())
}

/// A time line for the email text.
///
/// With the zone at the end: the text is read by a person in another city, and "14:00" without
/// a zone they would take as their own. In the invitation itself the time is in UTC:
/// the calendar will not get it wrong; the eye does.
fn when_line(starts_at: i64, ends_at: i64) -> String {
    let start = Local.timestamp_opt(starts_at, 0).single();
    let end = Local.timestamp_opt(ends_at, 0).single();

    match (start, end) {
        (Some(start), Some(end)) => format!(
            "{} — {} (UTC{})",
            start.format("%d.%m.%Y %H:%M"),
            end.format("%H:%M"),
            start.format("%:z")
        ),
        _ => String::new(),
    }
}

/// What to do with one's own meeting.
#[derive(Debug, Deserialize)]
pub struct EventForm {
    pub id: i64,
    /// `cancel` cancels and informs the attendees, `remove` removes an already
    /// cancelled one from the calendar.
    pub action: String,
    /// Which week was shown: we return there.
    #[serde(default)]
    pub week: i64,
}

pub async fn event_action(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<EventForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let back = if form.week == 0 {
        "/calendar".to_string()
    } else {
        format!("/calendar?week={}", form.week)
    };

    let done = match form.action.as_str() {
        "cancel" => cancel_meeting(&state, user.id, form.id).await,
        "remove" => state.store.delete_event(user.id, form.id),
        _ => Ok(()),
    };

    match done {
        Ok(()) => Redirect::to(&back).into_response(),
        Err(e) => {
            let sep = if back.contains('?') { '&' } else { '?' };
            Redirect::to(&format!(
                "{back}{sep}failed={}",
                super::urlencode(&super::explain(&e))
            ))
            .into_response()
        }
    }
}

/// Cancels one's own meeting: the attendees get a cancellation, the meeting stays in the grid
/// crossed out.
pub(super) async fn cancel_meeting(state: &AppState, user_id: i64, id: i64) -> anyhow::Result<()> {
    let Some((event, attendees, sequence)) = state.store.own_event(user_id, id)? else {
        // Someone else's meeting (from an invitation) cannot be cancelled: it is answered.
        return Ok(());
    };
    if event.cancelled {
        return Ok(());
    }

    state.store.cancel_event(user_id, id)?;
    // A meeting from a booking: if it is cancelled, so is the booking, and its time is
    // free again for other guests.
    if let Some(booking) = state.store.booking_by_event(user_id, &event.uid)? {
        state.store.cancel_booking(booking.id)?;
        if let Some(prospect) = booking.prospect_id {
            state.store.log_event(prospect, "unbooked", &booking.starts_at.to_string())?;
        }
    }

    if attendees.is_empty() {
        return Ok(());
    }

    // The cancellation leaves from the same mailbox the invitation came from.
    let Some(account) = state
        .store
        .list_accounts(user_id)?
        .into_iter()
        .find(|a| a.email.eq_ignore_ascii_case(&event.organizer))
    else {
        return Ok(());
    };

    let meeting = crate::ics::NewMeeting {
        summary: event.summary.clone(),
        location: event.location.clone(),
        description: String::new(),
        starts_at: event.starts_at,
        ends_at: event.ends_at.unwrap_or(event.starts_at + 3600),
        organizer: account.email.clone(),
        attendees: attendees.clone(),
    };
    let body = crate::ics::cancellation(&meeting, &event.uid, sequence + 1);

    let outgoing = crate::smtp::Outgoing {
        from_name: account.label.clone(),
        from_addr: account.email.clone(),
        to: attendees,
        subject: format!("{} {}", crate::i18n::word("invite_cancel_subject"), event.summary),
        text: format!(
            "{}\n\n{}\n{}",
            crate::i18n::word("invite_cancel_body"),
            event.summary,
            when_line(meeting.starts_at, meeting.ends_at)
        ),
        attachments: vec![crate::smtp::OutgoingFile {
            name: "cancel.ics".into(),
            mime: "text/calendar; method=CANCEL; charset=utf-8".into(),
            bytes: body.into_bytes(),
        }],
        ..Default::default()
    };

    let prepared = crate::smtp::build(&outgoing)?;
    state.store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id,
        account_id: account.id,
        subject: outgoing.subject.clone(),
        recipients: prepared.recipients.clone(),
        raw: prepared.raw.clone(),
        message_id: prepared.message_id.clone(),
        send_at: chrono::Utc::now().timestamp(),
    })?;

    Ok(())
}

// ── Subscription ────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct FeedForm {
    /// `make` issues an address (anew as well), `drop` turns it off.
    #[serde(default)]
    pub action: String,
}

/// How many days back we serve meetings in the subscription: yesterday's are still looked for
/// in a phone calendar, last year's are not.
const FEED_BACK_DAYS: i64 = 90;

/// The full subscription address.
fn feed_address(secret: &str) -> String {
    format!("{}/cal/{secret}.ics", crate::outreach::public_base())
}

/// The calendar subscription: issue an address or turn it off.
pub async fn feed_action(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<FeedForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    match form.action.as_str() {
        "make" => match state.store.make_calendar_feed(user.id) {
            Ok(secret) => {
                // The secret does not travel in the page address: only the "show" mark does.
                state.shown.put_feed(user.id, feed_address(&secret));
                crate::audit::note(&state.store, Some(&user), "cal_feed_made", "", "");
                Redirect::to("/calendar?feed=1").into_response()
            }
            Err(e) => Redirect::to(&format!("/calendar?failed={}", super::urlencode(&super::explain(&e)))).into_response(),
        },
        "drop" => {
            if state.store.drop_calendar_feed(user.id).unwrap_or(false) {
                crate::audit::note(&state.store, Some(&user), "cal_feed_dropped", "", "");
            }
            Redirect::to("/calendar?saved=cal_feed_dropped").into_response()
        }
        _ => Redirect::to("/calendar").into_response(),
    }
}

/// The calendar itself, for whoever knows the address: a phone calendar has no session
/// and nowhere to get one. An unknown address gets "not found", without details.
pub async fn feed(State(state): State<AppState>, axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    let secret = name.strip_suffix(".ics").unwrap_or(&name);
    let Ok(Some((user_id, login))) = state.store.calendar_feed_owner(secret) else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    let since = chrono::Utc::now().timestamp() - FEED_BACK_DAYS * 86_400;
    let events = match state.store.events_for_feed(user_id, since) {
        Ok(events) => events,
        Err(e) => return render_error(e),
    };
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/calendar; charset=utf-8"),
            // A foreign cache on the way has no reason to keep this.
            (axum::http::header::CACHE_CONTROL, "private, max-age=300"),
        ],
        crate::ics::feed(&format!("mailrust — {login}"), &events),
    )
        .into_response()
}

#[cfg(test)]
mod month_tests {
    use super::shift_months;
    use chrono::NaiveDate;

    fn first(year: i32, month: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, 1).unwrap()
    }

    #[test]
    fn months_page_across_the_year_boundary() {
        assert_eq!(shift_months(first(2026, 10), 0), first(2026, 10));
        assert_eq!(shift_months(first(2026, 10), 1), first(2026, 11));
        assert_eq!(shift_months(first(2026, 10), 3), first(2027, 1));
        assert_eq!(shift_months(first(2026, 1), -1), first(2025, 12));
        assert_eq!(shift_months(first(2026, 10), -22), first(2024, 12));
        assert_eq!(shift_months(first(2026, 12), 12), first(2027, 12));
    }
}
