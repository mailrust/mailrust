// SPDX-License-Identifier: AGPL-3.0-only
//! Time in the person's zone, not the server's.
//!
//! Everything shown on screen used to be computed in the zone of the machine
//! running the client: `chrono::Local`. While the person and the server are in one
//! city, the difference is invisible. Travel, and an email that arrived at ten
//! in the morning is labelled four at night, "today" does not start at midnight,
//! and "snooze until tomorrow" wakes an email in the middle of the working day.
//!
//! Here our own `Local` is declared with the same face as chrono's: modules
//! only need to change an import line. Which zone is behind it is decided by the request:
//! the browser reports its zone in a cookie, the middleware puts it into the task's memory,
//! and all calculations inside the handler run in it.
//!
//! Outside a request, in background tasks, there is no person's zone, and `Local` behaves
//! as before: the server's zone. All the bookkeeping is deliberately left there
//! (daily send counters, database copy names): background work writes it,
//! and reading it in another zone would mean missing the key.

use std::future::Future;

use chrono::{DateTime, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, Offset, TimeZone, Utc};
use chrono_tz::Tz;

/// The cookie with the browser's zone: `Asia/Seoul`, `Europe/Berlin`.
pub const ZONE_COOKIE: &str = "mailrust_tz";

tokio::task_local! {
    static ZONE: Option<Tz>;
}

/// The current request's zone, if known.
fn zone() -> Option<Tz> {
    ZONE.try_with(|zone| *zone).ok().flatten()
}

/// The current request's zone name; empty means the browser did not name it.
pub fn zone_name() -> String {
    zone().map(|zone| zone.name().to_string()).unwrap_or_default()
}

/// Parses a zone name from the cookie. A foreign value is not trusted: it is the person's
/// input, and garbage in it means "zone unknown", not an error.
pub fn parse_zone(raw: &str) -> Option<Tz> {
    raw.trim().parse::<Tz>().ok()
}

/// Runs a request handler in the person's zone.
pub async fn scope<F: Future>(zone: Option<Tz>, work: F) -> F::Output {
    ZONE.scope(zone, work).await
}

/// "Local time": the person's if it is their request, otherwise the server's.
#[derive(Clone, Copy, Debug)]
pub struct Local;

impl Local {
    pub fn now() -> DateTime<Local> {
        Utc::now().with_timezone(&Local)
    }
}

impl TimeZone for Local {
    type Offset = FixedOffset;

    fn from_offset(_: &FixedOffset) -> Self {
        Local
    }

    #[allow(deprecated)]
    fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<FixedOffset> {
        match zone() {
            Some(zone) => zone.offset_from_local_date(local).map(|o| o.fix()),
            None => chrono::Local.offset_from_local_date(local),
        }
    }

    fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
        match zone() {
            Some(zone) => zone.offset_from_local_datetime(local).map(|o| o.fix()),
            None => chrono::Local.offset_from_local_datetime(local),
        }
    }

    #[allow(deprecated)]
    fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
        match zone() {
            Some(zone) => zone.offset_from_utc_date(utc).fix(),
            None => chrono::Local.offset_from_utc_date(utc),
        }
    }

    fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
        match zone() {
            Some(zone) => zone.offset_from_utc_datetime(utc).fix(),
            None => chrono::Local.offset_from_utc_datetime(utc),
        }
    }
}

// ── How time is written on screen ─────────────────────────────────────────
//
// The forms are gathered here rather than scattered over screens: the list,
// Today and the calendar used to have their own sets, and a full date looked
// like "07.10.2026 04:05" in any language. Months and weekdays come from the
// dictionary, the "day month" order is shared by both languages.

/// The interface dictionary.
pub type Dict = std::collections::HashMap<String, String>;

fn at(timestamp: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(timestamp, 0).single()
}

fn listed(dict: &Dict, key: &str, index: usize) -> String {
    dict.get(key)
        .and_then(|list| list.split(',').nth(index))
        .map(|word| word.trim().to_string())
        .unwrap_or_default()
}

fn word(dict: &Dict, key: &str) -> String {
    dict.get(key).cloned().unwrap_or_default()
}

/// The day of the month as the language writes it before a month: "5" in most languages,
/// "5." in German and Czech ("5. Oktober"). The form is the dictionary's `date_day`.
pub fn day_of_month(dict: &Dict, day: u32) -> String {
    match dict.get("date_day") {
        Some(form) if form.contains("{day}") => form.replace("{day}", &day.to_string()),
        _ => day.to_string(),
    }
}

/// A weekday inside a sentence: "on thursday" in the languages that write weekdays in small
/// letters, while English and German always write them with a capital.
pub fn weekday_inline(dict: &Dict, weekday: &str) -> String {
    match dict.get("locale_code").map(String::as_str) {
        Some("en" | "de") => weekday.to_string(),
        _ => weekday.to_lowercase(),
    }
}

/// How many days ago that day was: 0 is today, 1 yesterday, −1 tomorrow.
fn days_ago(moment: &DateTime<Local>) -> i64 {
    (Local::now().date_naive() - moment.date_naive()).num_days()
}

/// Whether two moments fall on one day.
pub fn same_day(a: i64, b: i64) -> bool {
    matches!((at(a), at(b)), (Some(a), Some(b)) if a.date_naive() == b.date_naive())
}

/// Hours and minutes: "04:40".
pub fn clock(timestamp: i64) -> String {
    at(timestamp).map(|t| t.format("%H:%M").to_string()).unwrap_or_default()
}

/// A day heading in the list: "Today", "Yesterday", "Monday, 5 October",
/// "28 September", "28 September 2025".
///
/// The weekday is written only for the nearest week: there a person thinks "on
/// Monday", further on in numbers.
pub fn day_label(timestamp: i64, dict: &Dict) -> String {
    use chrono::Datelike;

    let Some(moment) = at(timestamp) else {
        return String::new();
    };
    let month = listed(dict, "months_full", moment.month0() as usize);

    match days_ago(&moment) {
        0 => word(dict, "day_today"),
        1 => word(dict, "day_yesterday"),
        2..=6 => {
            let weekday = word(dict, &format!("weekday_{}", moment.weekday().num_days_from_monday()));
            format!("{weekday}, {} {month}", day_of_month(dict, moment.day()))
        }
        _ if moment.year() == Local::now().year() => format!("{} {month}", day_of_month(dict, moment.day())),
        _ => format!("{} {month} {}", day_of_month(dict, moment.day()), moment.year()),
    }
}

/// A full date without time: "Wednesday, 7 October".
pub fn date_long(timestamp: i64, dict: &Dict) -> String {
    use chrono::Datelike;

    let Some(moment) = at(timestamp) else {
        return String::new();
    };
    let weekday = word(dict, &format!("weekday_{}", moment.weekday().num_days_from_monday()));
    let month = listed(dict, "months_full", moment.month0() as usize);
    format!("{weekday}, {} {month}", day_of_month(dict, moment.day()))
}

/// A short date: "5 Oct", and in another year "5 Oct 2025".
pub fn date_short(timestamp: i64, dict: &Dict) -> String {
    use chrono::Datelike;

    let Some(moment) = at(timestamp) else {
        return String::new();
    };
    let month = listed(dict, "months_short", moment.month0() as usize);

    if moment.year() == Local::now().year() {
        format!("{} {month}", day_of_month(dict, moment.day()))
    } else {
        format!("{} {month} {}", day_of_month(dict, moment.day()), moment.year())
    }
}

/// When, in one short form: the time today, otherwise the date.
pub fn brief(timestamp: i64, dict: &Dict) -> String {
    match at(timestamp) {
        Some(moment) if days_ago(&moment) == 0 => clock(timestamp),
        Some(_) => date_short(timestamp, dict),
        None => String::new(),
    }
}

/// Full date and time: "7 Oct 2026, 04:05". The year is always written: this
/// form stands in the email header and in a tooltip, where there is nothing to infer it from.
pub fn full(timestamp: i64, dict: &Dict) -> String {
    use chrono::Datelike;

    let Some(moment) = at(timestamp) else {
        return String::new();
    };
    let month = listed(dict, "months_short", moment.month0() as usize);
    format!("{} {month} {}, {}", day_of_month(dict, moment.day()), moment.year(), moment.format("%H:%M"))
}

/// Time without words, `2026-10-09 14:05`, by the person's clock.
///
/// For the model: a date in words ("9 Oct") is already text in the interface
/// language, and the model used it to decide which language to answer an
/// English email in.
pub fn stamp(timestamp: i64) -> String {
    at(timestamp).map(|moment| moment.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

/// The near future in words: "today 14:00", "tomorrow 09:00",
/// "12 Aug, 09:00", for events and snoozed emails coming back.
pub fn soon(timestamp: i64, dict: &Dict) -> String {
    let Some(moment) = at(timestamp) else {
        return String::new();
    };
    let time = moment.format("%H:%M");

    match days_ago(&moment) {
        0 => format!("{} {time}", word(dict, "day_today").to_lowercase()),
        -1 => format!("{} {time}", word(dict, "today_tomorrow")),
        _ => format!("{}, {time}", date_short(timestamp, dict)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict() -> Dict {
        let mut d = Dict::new();
        d.insert("day_today".into(), "Today".into());
        d.insert("day_yesterday".into(), "Yesterday".into());
        d.insert("today_tomorrow".into(), "tomorrow".into());
        d.insert("months_short".into(), "Jan,Feb,Mar,Apr,May,Jun,Jul,Aug,Sep,Oct,Nov,Dec".into());
        d.insert(
            "months_full".into(),
            "January,February,March,April,May,June,July,August,September,October,November,December".into(),
        );
        for (i, name) in ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"]
            .iter()
            .enumerate()
        {
            d.insert(format!("weekday_{i}"), name.to_string());
        }
        d
    }

    /// A day heading counts from "today" in the person's zone: an email
    /// that arrived at 23:30 Moscow time arrived tomorrow for Seoul.
    #[tokio::test]
    async fn day_label_follows_the_zone() {
        let d = dict();
        let now = Utc::now().timestamp();

        let today = scope(parse_zone("Asia/Seoul"), async { day_label(now, &d) }).await;
        assert_eq!(today, "Today");

        let yesterday = scope(parse_zone("Asia/Seoul"), async { day_label(now - 86400, &d) }).await;
        assert_eq!(yesterday, "Yesterday");

        // Three days ago: with the weekday and the month in words.
        let earlier = scope(parse_zone("Asia/Seoul"), async { day_label(now - 3 * 86400, &d) }).await;
        assert!(earlier.contains(", "), "expected 'weekday, day month', got '{earlier}'");

        // A year ago: with the year and without the weekday.
        let old = scope(parse_zone("Asia/Seoul"), async { day_label(now - 400 * 86400, &d) }).await;
        assert!(old.ends_with(char::is_numeric) && !old.contains(','), "got '{old}'");
    }

    #[tokio::test]
    async fn full_date_is_spelled_with_month_word() {
        let d = dict();
        // 7 October 2026, 01:05 UTC.
        let seoul = scope(parse_zone("Asia/Seoul"), async { full(1_791_335_100, &d) }).await;
        assert_eq!(seoul, "7 Oct 2026, 10:05");
    }

    /// The same second reads differently in Seoul and in Moscow, and
    /// matches the server's zone when there is no request.
    #[tokio::test]
    async fn zone_follows_the_request() {
        // 7 October 2026, 01:05 UTC.
        let moment = 1_791_335_100;

        let seoul = scope(parse_zone("Asia/Seoul"), async {
            Local.timestamp_opt(moment, 0).single().unwrap().format("%d %H:%M").to_string()
        })
        .await;
        assert_eq!(seoul, "07 10:05");

        let moscow = scope(parse_zone("Europe/Moscow"), async {
            Local.timestamp_opt(moment, 0).single().unwrap().format("%d %H:%M").to_string()
        })
        .await;
        assert_eq!(moscow, "07 04:05");

        // The day has not changed yet in New York.
        let york = scope(parse_zone("America/New_York"), async {
            Local.timestamp_opt(moment, 0).single().unwrap().format("%d %H:%M").to_string()
        })
        .await;
        assert_eq!(york, "06 21:05");

        let server = chrono::Local.timestamp_opt(moment, 0).single().unwrap().format("%d %H:%M").to_string();
        let outside = Local.timestamp_opt(moment, 0).single().unwrap().format("%d %H:%M").to_string();
        assert_eq!(outside, server);
    }

    /// "Tomorrow at nine" typed by a person means nine in their zone.
    #[tokio::test]
    async fn typed_time_is_read_in_the_zone() {
        let naive = NaiveDate::from_ymd_opt(2026, 10, 8).unwrap().and_hms_opt(9, 0, 0).unwrap();

        let seoul = scope(parse_zone("Asia/Seoul"), async {
            Local.from_local_datetime(&naive).single().unwrap().timestamp()
        })
        .await;
        let moscow = scope(parse_zone("Europe/Moscow"), async {
            Local.from_local_datetime(&naive).single().unwrap().timestamp()
        })
        .await;

        // Seoul is six hours ahead of Moscow: its nine in the morning comes earlier.
        assert_eq!(moscow - seoul, 6 * 3600);
    }

    #[test]
    fn garbage_is_no_zone() {
        assert!(parse_zone("Asia/Seoul").is_some());
        assert!(parse_zone("").is_none());
        assert!(parse_zone("../../etc/passwd").is_none());
        assert!(parse_zone("<script>").is_none());
    }
}
