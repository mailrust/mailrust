// SPDX-License-Identifier: AGPL-3.0-only
//! Booking a meeting: free slots.
//!
//! "When suits you?" is three emails back and forth for one time.
//! The booking page shows the guest slots when the host really is
//! free: working hours minus what is already in the calendar. The guest
//! picks one, and the event lands for both.
//!
//! Only arithmetic here, without the database and the network: booking hours and busy
//! intervals turn into slots. That is what the tests check: daylight saving changes,
//! day boundaries and events that only touch a slot.

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;

/// The shortest and longest meeting that can be booked.
pub const MINUTES: [i64; 6] = [15, 20, 30, 45, 60, 90];

/// How many days ahead booking opens, at most.
pub const MAX_HORIZON: i64 = 90;

/// When the host accepts bookings: weekdays, hours and rules around a meeting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hours {
    /// Weekdays: 1 is Monday, 7 is Sunday.
    pub days: Vec<u32>,
    pub from_hour: u32,
    pub to_hour: u32,
    /// How long the meeting lasts.
    pub minutes: i64,
    /// How much free time to keep before and after other events.
    pub gap_minutes: i64,
    /// Not sooner than this many hours: nobody books "in five minutes".
    pub notice_hours: i64,
    /// How many days ahead booking is open.
    pub horizon_days: i64,
}

impl Hours {
    /// The step between slot starts: half-hour meetings by the half hour,
    /// others by the quarter hour, so 45 minutes do not lose 15 every hour.
    pub fn step(&self) -> i64 {
        if self.minutes % 30 == 0 { 30 } else { 15 }
    }
}

/// Weekdays as a "12345" string, and back. Repeats and garbage are dropped.
pub fn parse_days(raw: &str) -> Vec<u32> {
    let mut days: Vec<u32> = raw.chars().filter_map(|c| c.to_digit(10)).filter(|day| (1..=7).contains(day)).collect();
    days.sort_unstable();
    days.dedup();
    days
}

pub fn days_text(days: &[u32]) -> String {
    parse_days(&days.iter().map(|day| day.to_string()).collect::<String>()).iter().map(|day| day.to_string()).collect()
}

/// Free slots as start times, in order.
///
/// `busy` holds busy intervals (start, end) from the host's calendar; a slot
/// does not fit if it touches any of them or comes closer than
/// the required gap. `zone` is the host's zone: their booking hours are set in it.
pub fn slots(hours: &Hours, zone: Tz, busy: &[(i64, i64)], now: i64) -> Vec<i64> {
    let length = hours.minutes.max(5) * 60;
    let step = hours.step() * 60;
    let gap = hours.gap_minutes.max(0) * 60;
    let earliest = now + hours.notice_hours.max(0) * 3600;
    let Some(today) = DateTime::<Utc>::from_timestamp(now, 0).map(|moment| moment.with_timezone(&zone).date_naive()) else {
        return Vec::new();
    };
    let (from, to) = (hours.from_hour.min(24) as i64 * 3600, hours.to_hour.min(24) as i64 * 3600);

    let mut out = Vec::new();
    for offset in 0..=hours.horizon_days.clamp(0, MAX_HORIZON) {
        let day = today + Duration::days(offset);
        if !hours.days.contains(&day.weekday().number_from_monday()) {
            continue;
        }
        let mut second = from;
        while second + length <= to {
            if let Some(start) = moment(zone, day, second) {
                let end = start + length;
                let taken = busy.iter().any(|(from, to)| start < to + gap && end > from - gap);
                if start >= earliest && !taken {
                    out.push(start);
                }
            }
            second += step;
        }
    }
    out
}

/// A moment from a day and a second of the day in a zone. An hour that does not exist that day
/// (clocks moving forward) cannot occur; a repeated hour takes the first.
fn moment(zone: Tz, day: NaiveDate, second: i64) -> Option<i64> {
    let time = chrono::NaiveTime::from_num_seconds_from_midnight_opt(second as u32, 0)?;
    zone.from_local_datetime(&day.and_time(time)).earliest().map(|at| at.timestamp())
}

/// Slots by day in the viewer's zone: for a guest from another city, their
/// Thursday may start on the host's Wednesday evening.
pub fn by_day(slots: &[i64], zone: Tz) -> Vec<(NaiveDate, Vec<i64>)> {
    let mut out: Vec<(NaiveDate, Vec<i64>)> = Vec::new();
    for start in slots {
        let Some(day) = DateTime::<Utc>::from_timestamp(*start, 0).map(|moment| moment.with_timezone(&zone).date_naive()) else {
            continue;
        };
        match out.last_mut() {
            Some((last, list)) if *last == day => list.push(*start),
            _ => out.push((day, vec![*start])),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(zone: Tz, text: &str) -> i64 {
        let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
        zone.from_local_datetime(&naive).earliest().unwrap().timestamp()
    }

    fn hours() -> Hours {
        Hours { days: vec![1, 2, 3, 4, 5], from_hour: 10, to_hour: 13, minutes: 30, gap_minutes: 0, notice_hours: 0, horizon_days: 1 }
    }

    fn clock(zone: Tz, slots: &[i64]) -> Vec<String> {
        slots.iter().map(|at| DateTime::<Utc>::from_timestamp(*at, 0).unwrap().with_timezone(&zone).format("%d %H:%M").to_string()).collect()
    }

    #[test]
    fn slots_follow_the_hosts_working_hours_and_days() {
        let moscow: Tz = "Europe/Moscow".parse().unwrap();
        // Friday, early morning: there are slots today, tomorrow is Saturday: none.
        let now = at(moscow, "2026-10-16 07:00");
        let free = slots(&hours(), moscow, &[], now);
        assert_eq!(clock(moscow, &free), vec!["16 10:00", "16 10:30", "16 11:00", "16 11:30", "16 12:00", "16 12:30"]);
        // An hour-long meeting: slots by the half hour, the last one ends exactly at the end of hours.
        let long = Hours { minutes: 60, ..hours() };
        assert_eq!(clock(moscow, &slots(&long, moscow, &[], now)), vec!["16 10:00", "16 10:30", "16 11:00", "16 11:30", "16 12:00"]);
        // Forty-five minutes: by the quarter hour.
        let odd = Hours { minutes: 45, ..hours() };
        assert_eq!(clock(moscow, &slots(&odd, moscow, &[], now)).len(), 10);
        // Booking is open a week ahead: Monday is in it.
        let week = Hours { horizon_days: 3, ..hours() };
        assert!(clock(moscow, &slots(&week, moscow, &[], now)).contains(&"19 10:00".to_string()));
    }

    #[test]
    fn busy_time_and_the_gap_around_it_give_no_slots() {
        let moscow: Tz = "Europe/Moscow".parse().unwrap();
        let now = at(moscow, "2026-10-16 07:00");
        // A meeting 11:00–11:45: slots 11:00 and 11:30 are taken, 10:30 is free, it only touches it.
        let busy = [(at(moscow, "2026-10-16 11:00"), at(moscow, "2026-10-16 11:45"))];
        assert_eq!(clock(moscow, &slots(&hours(), moscow, &busy, now)), vec!["16 10:00", "16 10:30", "16 12:00", "16 12:30"]);
        // With a quarter-hour gap, what stands right next to it goes too.
        let spaced = Hours { gap_minutes: 15, ..hours() };
        assert_eq!(clock(moscow, &slots(&spaced, moscow, &busy, now)), vec!["16 10:00", "16 12:00", "16 12:30"]);
        // "Not sooner than three hours": nothing before 10:00, the day starts later.
        let noticed = Hours { notice_hours: 4, ..hours() };
        assert_eq!(clock(moscow, &slots(&noticed, moscow, &[], now)), vec!["16 11:00", "16 11:30", "16 12:00", "16 12:30"]);
    }

    #[test]
    fn a_daylight_saving_change_gives_no_slot_in_a_missing_hour() {
        let berlin: Tz = "Europe/Berlin".parse().unwrap();
        // On 29 March 2026 in Berlin 01:59 is followed by 03:00: there is no hour from two to three.
        let night = Hours { days: vec![7], from_hour: 1, to_hour: 4, minutes: 30, gap_minutes: 0, notice_hours: 0, horizon_days: 0 };
        let now = at(berlin, "2026-03-29 00:10");
        assert_eq!(clock(berlin, &slots(&night, berlin, &[], now)), vec!["29 01:00", "29 01:30", "29 03:00", "29 03:30"]);
    }

    #[test]
    fn a_guest_sees_slots_by_their_own_days() {
        let moscow: Tz = "Europe/Moscow".parse().unwrap();
        let tokyo: Tz = "Asia/Tokyo".parse().unwrap();
        let evening = Hours { days: vec![5], from_hour: 17, to_hour: 19, minutes: 30, gap_minutes: 0, notice_hours: 0, horizon_days: 0 };
        let free = slots(&evening, moscow, &[], at(moscow, "2026-10-16 07:00"));
        // In Moscow this is one Friday evening; in Tokyo 17:00 Moscow time is 23:00, and 18:00 is already Saturday.
        let seen = by_day(&free, tokyo);
        assert_eq!(seen.iter().map(|(day, list)| (day.to_string(), list.len())).collect::<Vec<_>>(), vec![("2026-10-16".to_string(), 2), ("2026-10-17".to_string(), 2)]);
        assert_eq!(by_day(&free, moscow).len(), 1);
    }

    #[test]
    fn weekdays_are_read_from_a_string_without_garbage() {
        assert_eq!(parse_days("5 3,1 x 9 3"), vec![1, 3, 5]);
        assert_eq!(days_text(&[7, 1, 1]), "17");
        assert!(parse_days("").is_empty());
    }
}
