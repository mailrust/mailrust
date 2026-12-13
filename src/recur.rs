// SPDX-License-Identifier: AGPL-3.0-only
//! Recurring events: "every Tuesday at 14:00".
//!
//! The rule is stored as a string, as it arrived, and expanded when shown.
//! Creating a row in the database for every Tuesday until the end of time is impossible: a
//! rule without an end has endlessly many of them, and moving one
//! event would mean rewriting them all.
//!
//! We understand what people use: daily, weekly (with weekdays),
//! monthly and yearly, with an interval, a limit on the number of repeats and on
//! a date. Rare tricks like "the second Tuesday of the month" are not parsed:
//! such an event shows once, on its start date.

use chrono::{DateTime, Datelike, Duration, TimeZone, Weekday};

use crate::when::Local;

/// A parsed rule.
#[derive(Debug, Clone, Default)]
pub struct Rule {
    freq: Freq,
    interval: i64,
    /// How many repeats in total, counting the first.
    count: Option<i64>,
    /// Until which moment to repeat, inclusive.
    until: Option<i64>,
    /// Weekdays for a weekly rule.
    days: Vec<Weekday>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Freq {
    #[default]
    None,
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

/// Parses a rule string.
///
/// An unknown rule is no reason to lose the event: we return an empty one, and it
/// shows once, on its date.
pub fn parse(rrule: &str) -> Rule {
    let mut rule = Rule {
        interval: 1,
        ..Default::default()
    };

    for part in rrule.split(';') {
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };

        match name.trim().to_ascii_uppercase().as_str() {
            "FREQ" => {
                rule.freq = match value.trim().to_ascii_uppercase().as_str() {
                    "DAILY" => Freq::Daily,
                    "WEEKLY" => Freq::Weekly,
                    "MONTHLY" => Freq::Monthly,
                    "YEARLY" => Freq::Yearly,
                    _ => Freq::None,
                }
            }
            "INTERVAL" => rule.interval = value.trim().parse().unwrap_or(1).max(1),
            "COUNT" => rule.count = value.trim().parse().ok(),
            "UNTIL" => rule.until = parse_until(value.trim()),
            "BYDAY" => {
                rule.days = value
                    .split(',')
                    .filter_map(|day| weekday_of(day.trim()))
                    .collect()
            }
            _ => {}
        }
    }

    rule
}

fn parse_until(value: &str) -> Option<i64> {
    if let Some(stripped) = value.strip_suffix('Z') {
        let naive = chrono::NaiveDateTime::parse_from_str(stripped, "%Y%m%dT%H%M%S").ok()?;
        return Some(chrono::Utc.from_utc_datetime(&naive).timestamp());
    }

    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S") {
        return Local.from_local_datetime(&naive).single().map(|t| t.timestamp());
    }

    let date = chrono::NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
    Local
        .from_local_datetime(&date.and_hms_opt(23, 59, 59)?)
        .single()
        .map(|t| t.timestamp())
}

/// A two-letter weekday. A prefix like `2TU` ("the second Tuesday")
/// is dropped: we do not expand the rule that precisely anyway.
fn weekday_of(raw: &str) -> Option<Weekday> {
    let letters: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();

    Some(match letters.as_str() {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    })
}

/// How many repeats in a row we skip before giving up.
///
/// A rule like "every year" makes showing a distant week go through
/// dozens of years. The limit saves us from looping on a broken
/// rule, for example one with a zero interval.
const MAX_STEPS: usize = 4000;

/// All repeats of an event that fall into a period.
///
/// The start is taken from the first occurrence: the rule describes how it repeats,
/// it does not set the time by itself.
pub fn occurrences(starts_at: i64, rrule: &str, from: i64, to: i64) -> Vec<i64> {
    let rule = parse(rrule);

    // Without a rule there is one event: the ordinary, most common case.
    if rule.freq == Freq::None {
        return if starts_at >= from && starts_at < to {
            vec![starts_at]
        } else {
            Vec::new()
        };
    }

    let Some(first) = Local.timestamp_opt(starts_at, 0).single() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut current = first;
    let mut steps = 0usize;
    let mut made = 0i64;

    while steps < MAX_STEPS {
        steps += 1;

        // The rule ended, by date or by the number of repeats.
        if let Some(until) = rule.until {
            if current.timestamp() > until {
                break;
            }
        }
        if let Some(count) = rule.count {
            if made >= count {
                break;
            }
        }

        // Went past the shown period: further on everything is only later.
        if current.timestamp() >= to {
            break;
        }

        let fits = match rule.freq {
            // A weekly rule lists its weekdays separately:
            // "on Tuesdays and Thursdays" is one rule, not two.
            Freq::Weekly if !rule.days.is_empty() => rule.days.contains(&current.weekday()),
            _ => true,
        };

        if fits {
            made += 1;
            if current.timestamp() >= from {
                out.push(current.timestamp());
            }
        }

        current = match next(current, &rule) {
            Some(next) => next,
            None => break,
        };
    }

    out
}

/// The rule's next step.
fn next(current: DateTime<Local>, rule: &Rule) -> Option<DateTime<Local>> {
    match rule.freq {
        Freq::Daily => Some(current + Duration::days(rule.interval)),

        // With listed days we go day by day: a step in weeks would shift
        // all the days at once, and Tuesday and Thursday would merge into one.
        Freq::Weekly if !rule.days.is_empty() => Some(current + Duration::days(1)),
        Freq::Weekly => Some(current + Duration::weeks(rule.interval)),

        Freq::Monthly => add_months(current, rule.interval),
        Freq::Yearly => add_months(current, rule.interval * 12),
        Freq::None => None,
    }
}

/// Adds months without going past the month's length.
///
/// An event on the 31st moves to the last day in February: dropping
/// it entirely is worse, the person expects it every month.
fn add_months(from: DateTime<Local>, months: i64) -> Option<DateTime<Local>> {
    let total = from.year() as i64 * 12 + from.month0() as i64 + months;
    let year = (total.div_euclid(12)) as i32;
    let month = total.rem_euclid(12) as u32 + 1;

    let last = last_day(year, month);
    let day = from.day().min(last);

    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
    let naive = date.and_hms_opt(from.hour24(), from.minute24(), from.second24())?;
    Local.from_local_datetime(&naive).single()
}

fn last_day(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first_next = chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1);
    let this = chrono::NaiveDate::from_ymd_opt(year, month, 1);
    match (first_next, this) {
        (Some(next), Some(_)) => next.pred_opt().map(|d| d.day()).unwrap_or(28),
        _ => 28,
    }
}

/// Small wrappers: in `chrono` these methods come from a trait there is
/// no reason to pull into the whole module's scope.
trait Clock {
    fn hour24(&self) -> u32;
    fn minute24(&self) -> u32;
    fn second24(&self) -> u32;
}

impl Clock for DateTime<Local> {
    fn hour24(&self) -> u32 {
        chrono::Timelike::hour(self)
    }
    fn minute24(&self) -> u32 {
        chrono::Timelike::minute(self)
    }
    fn second24(&self) -> u32 {
        chrono::Timelike::second(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(text: &str) -> i64 {
        let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
        Local.from_local_datetime(&naive).single().unwrap().timestamp()
    }

    fn days(list: &[i64]) -> Vec<String> {
        list.iter()
            .map(|ts| {
                Local
                    .timestamp_opt(*ts, 0)
                    .single()
                    .unwrap()
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn without_a_rule_there_is_one_event() {
        let start = stamp("2026-08-12 14:00");
        let out = occurrences(start, "", stamp("2026-08-10 00:00"), stamp("2026-08-17 00:00"));
        assert_eq!(days(&out), ["2026-08-12 14:00"]);

        // It must not appear outside the shown week.
        let out = occurrences(start, "", stamp("2026-08-17 00:00"), stamp("2026-08-24 00:00"));
        assert!(out.is_empty());
    }

    #[test]
    fn weekly_on_two_days() {
        // The event was created on a Tuesday and repeats on Tuesdays and Thursdays.
        let start = stamp("2026-08-11 14:00");
        let out = occurrences(
            start,
            "FREQ=WEEKLY;BYDAY=TU,TH",
            stamp("2026-08-10 00:00"),
            stamp("2026-08-17 00:00"),
        );
        assert_eq!(days(&out), ["2026-08-11 14:00", "2026-08-13 14:00"]);

        // And the next week too: the rule has no end.
        let out = occurrences(
            start,
            "FREQ=WEEKLY;BYDAY=TU,TH",
            stamp("2026-08-17 00:00"),
            stamp("2026-08-24 00:00"),
        );
        assert_eq!(days(&out), ["2026-08-18 14:00", "2026-08-20 14:00"]);
    }

    #[test]
    fn every_other_week_with_a_count_limit() {
        let start = stamp("2026-08-11 10:00");

        // Every two weeks: there must be no event next week.
        let out = occurrences(
            start,
            "FREQ=WEEKLY;INTERVAL=2",
            stamp("2026-08-17 00:00"),
            stamp("2026-08-24 00:00"),
        );
        assert!(out.is_empty(), "{:?}", days(&out));

        let out = occurrences(
            start,
            "FREQ=WEEKLY;INTERVAL=2",
            stamp("2026-08-24 00:00"),
            stamp("2026-08-31 00:00"),
        );
        assert_eq!(days(&out), ["2026-08-25 10:00"]);

        // Three repeats in total: the third is on 25 August, then nothing.
        let out = occurrences(
            start,
            "FREQ=WEEKLY;COUNT=3",
            stamp("2026-08-24 00:00"),
            stamp("2026-09-07 00:00"),
        );
        assert_eq!(days(&out), ["2026-08-25 10:00"]);
    }

    #[test]
    fn until_a_given_date() {
        let start = stamp("2026-08-11 10:00");
        let out = occurrences(
            start,
            "FREQ=DAILY;UNTIL=20260813T235959Z",
            stamp("2026-08-10 00:00"),
            stamp("2026-08-20 00:00"),
        );
        assert_eq!(
            days(&out),
            ["2026-08-11 10:00", "2026-08-12 10:00", "2026-08-13 10:00"]
        );
    }

    #[test]
    fn monthly_from_the_31st_is_not_lost_in_a_short_month() {
        let start = stamp("2026-01-31 09:00");
        let out = occurrences(
            start,
            "FREQ=MONTHLY",
            stamp("2026-02-01 00:00"),
            stamp("2026-03-01 00:00"),
        );
        // There is no 31 February: the event lands on the last day of the month.
        assert_eq!(days(&out), ["2026-02-28 09:00"]);
    }
}
