// SPDX-License-Identifier: AGPL-3.0-only
//! Analytics: how raw numbers from the database become what is seen on screen.
//!
//! Mail accumulates everything about itself: when it arrived, when it was replied to, what was opened, what
//! bounced. Until now it lay in corners: the funnel inside a campaign,
//! the count inside an issue, the week's flow on "Today". Here is the shared
//! arithmetic of the "Analytics" screen: a time period and its division into
//! columns, comparison with the previous period, the median, the mail service by
//! address, an outreach email summary by any attribute.
//!
//! Database queries are in `store::analytics`, screen assembly is in
//! `api::analytics`. Here is only what is computed without the database and is therefore
//! tested without it.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, NaiveDate};
use serde::Serialize;

use crate::store::analytics::{ByDay, SendRow};

/// Which periods the screen offers, in days.
pub const PERIODS: [i64; 4] = [7, 30, 90, 365];

/// The default period: a month is neither the noise of one week nor history yet.
pub const DEFAULT_PERIOD: i64 = 30;

/// A chart column: which local days it includes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket {
    /// The column's first day, as a local day number.
    pub from: i64,
    /// The day after the last one.
    pub to: i64,
}

pub fn date_of(day: i64) -> NaiveDate {
    NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default() + chrono::Duration::days(day)
}

fn day_of(date: NaiveDate) -> i64 {
    (date - NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default()).num_days()
}

/// Divides a period of `days` days ending on day `today` into columns.
///
/// Up to a month, one day per column. A quarter, by weeks: ninety columns
/// cannot be read on a phone screen. A year, by calendar months: "July
/// was quiet" is what a person says about a month, not about thirty days in a row.
pub fn buckets(days: i64, today: i64) -> Vec<Bucket> {
    let first = today - days + 1;
    if days <= 31 {
        return (first..=today).map(|day| Bucket { from: day, to: day + 1 }).collect();
    }
    if days <= 120 {
        // Weeks are counted back from today: the last one is full,
        // while the first starts at the beginning of the period and may be shorter.
        let weeks = (days + 6) / 7;
        return (0..weeks).rev().map(|back| Bucket { from: (today - back * 7 - 6).max(first), to: today - back * 7 + 1 }).collect();
    }
    let mut out = Vec::new();
    let mut cursor = date_of(first).with_day(1).unwrap_or_else(|| date_of(first));
    let last = date_of(today);
    while cursor <= last {
        let next = if cursor.month() == 12 { NaiveDate::from_ymd_opt(cursor.year() + 1, 1, 1) } else { NaiveDate::from_ymd_opt(cursor.year(), cursor.month() + 1, 1) }
            .unwrap_or(cursor + chrono::Duration::days(31));
        // The first month starts at the beginning of the period, the last ends today.
        out.push(Bucket { from: day_of(cursor).max(first), to: day_of(next).min(today + 1) });
        cursor = next;
    }
    out
}

/// A day in words ("11 Oct") by its number, regardless of zone: the number
/// is already local.
pub fn day_words(day: i64, dict: &crate::when::Dict) -> String {
    let date = date_of(day);
    let month = dict.get("months_short").and_then(|list| list.split(',').nth(date.month0() as usize)).map(str::trim).unwrap_or_default();
    format!("{} {month}", crate::when::day_of_month(dict, date.day()))
}

/// Spreads a per-day count over the columns.
pub fn fold(buckets: &[Bucket], by_day: &ByDay) -> Vec<i64> {
    buckets.iter().map(|bucket| by_day.iter().filter(|(day, _)| *day >= bucket.from && *day < bucket.to).map(|(_, count)| count).sum()).collect()
}


/// The middle of a series: half the values are not greater than it. The mean lies here:
/// one email replied to a month later would outweigh a hundred
/// replied to within an hour.
pub fn median(values: &[i64]) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    Some(sorted[(sorted.len() - 1) / 2])
}

/// A share in percent, as a whole number. Nothing to divide by means zero, not an error.
pub fn percent(part: i64, whole: i64) -> i64 {
    if whole <= 0 { 0 } else { (part * 100 + whole / 2) / whole }
}

/// How a number changed against the previous period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Nothing to compare with: the previous period had zero.
    None,
    /// By how many percent: plus means it grew, minus that it fell.
    By(i64),
}

pub fn change(now: i64, before: i64) -> Change {
    if before <= 0 {
        return Change::None;
    }
    Change::By(((now - before) * 100 + before / 2 * (now - before).signum()) / before)
}

/// A duration in digits and words: "40 min", "3 h 10 min", "2 d 4 h". The unit words
/// come from the dictionary (`stats_unit_min`, `_hour`, `_day`).
pub fn span_words(seconds: i64, dict: &crate::when::Dict) -> String {
    let unit = |key: &str| dict.get(key).cloned().unwrap_or_default();
    let minutes = (seconds.max(0) + 30) / 60;
    if minutes < 60 {
        return format!("{} {}", minutes.max(1), unit("stats_unit_min"));
    }
    let hours = minutes / 60;
    if hours < 24 {
        let rest = minutes % 60;
        return if rest == 0 { format!("{hours} {}", unit("stats_unit_hour")) } else { format!("{hours} {} {rest} {}", unit("stats_unit_hour"), unit("stats_unit_min")) };
    }
    let (days, rest) = (hours / 24, hours % 24);
    if rest == 0 { format!("{days} {}", unit("stats_unit_day")) } else { format!("{days} {} {rest} {}", unit("stats_unit_day"), unit("stats_unit_hour")) }
}

/// A duration in one unit, for a tile where a long string does not fit:
/// "47 min", "3.2 h", "4.9 d".
pub fn span_short(seconds: i64, words: &Words) -> String {
    let minutes = (seconds.max(0) + 30) / 60;
    if minutes < 60 {
        return format!("{} {}", minutes.max(1), words.get("stats_unit_min"));
    }
    let (per, unit) = if minutes < 24 * 60 { (60, "stats_unit_hour") } else { (24 * 60, "stats_unit_day") };
    let tenths = (minutes * 10 + per / 2) / per;
    // The fraction is written as is customary in the language: a comma in Russian, a dot in English.
    let (_, point) = crate::i18n::number_marks(words.locale);
    match tenths % 10 {
        0 => format!("{} {}", tenths / 10, words.get(unit)),
        part => format!("{}{point}{part} {}", tenths / 10, words.get(unit)),
    }
}

/// The mail service by address. Big services are named; everything else is "own
/// domain": companies, sites, universities. Services are worth distinguishing: an email
/// that Gmail puts in the inbox, Outlook may carry off to spam.
pub fn service_of(address: &str) -> &'static str {
    let domain = address.rsplit_once('@').map(|(_, domain)| domain).unwrap_or(address).trim().to_ascii_lowercase();
    let labels: Vec<&str> = domain.split('.').collect();
    // A service name at the start of someone else's domain (`outlook.evil.example`) does not
    // make it the service: a service is recognised only by its own domains: `name.zone`
    // or `name.co.zone`.
    let own_zone = labels.len() == 2 || (labels.len() == 3 && matches!(labels[1], "co" | "com"));
    let root = if own_zone { labels[0] } else { "" };
    match domain.as_str() {
        "gmail.com" | "googlemail.com" => "gmail",
        "mail.ru" | "bk.ru" | "list.ru" | "inbox.ru" | "internet.ru" => "mailru",
        "ya.ru" | "narod.ru" => "yandex",
        "icloud.com" | "me.com" | "mac.com" => "icloud",
        "proton.me" | "protonmail.com" | "pm.me" => "proton",
        "msn.com" => "outlook",
        _ => match root {
            "outlook" | "hotmail" | "live" => "outlook",
            "yahoo" | "ymail" => "yahoo",
            "yandex" => "yandex",
            _ => "own",
        },
    }
}

/// Services in the order we show them: big ones first.
pub const SERVICES: [&str; 8] = ["gmail", "outlook", "yahoo", "yandex", "mailru", "icloud", "proton", "own"];

/// An outreach email summary by one attribute value: campaign, step,
/// version, mailbox, service, hour.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tally {
    pub sent: i64,
    pub bounced: i64,
    /// Opened: of the emails where opens were counted (`seen` is how many such).
    pub opened: i64,
    pub seen: i64,
    /// Clicks: of the emails where they were counted (`linked`).
    pub clicked: i64,
    pub linked: i64,
    /// The email was replied to: it was the last one before the recipient's reply.
    pub answered: i64,
    /// Of the replies, those where the assistant heard interest.
    pub positive: i64,
    /// How many people at least one email reached. The reply share is counted from
    /// people, not from emails: three chain emails and one reply is
    /// "replied", not "replied to a third".
    pub reached: i64,
}

impl Tally {
    fn add(&mut self, row: &SendRow) {
        self.sent += 1;
        self.bounced += i64::from(row.bounced);
        if row.track_opens {
            self.seen += 1;
            self.opened += i64::from(row.opened);
        }
        if row.track_clicks {
            self.linked += 1;
            self.clicked += i64::from(row.clicked);
        }
        self.answered += i64::from(row.answered);
        self.positive += i64::from(row.positive);
    }

    /// Delivered: left and did not bounce.
    pub fn delivered(&self) -> i64 {
        self.sent - self.bounced
    }
}

/// Summarises outreach emails by the attribute named by `key`.
pub fn tally<K: Ord>(rows: &[SendRow], key: impl Fn(&SendRow) -> K) -> BTreeMap<K, Tally> {
    // A person is an address in its campaign: the same address in two
    // campaigns is two conversations, and they may reply in both.
    let mut out: BTreeMap<K, (Tally, BTreeSet<(i64, String)>)> = BTreeMap::new();
    for row in rows {
        let (tally, people) = out.entry(key(row)).or_default();
        tally.add(row);
        // The recipient is no longer in the database: whether they replied cannot be known: they are not among the people.
        if !row.bounced && row.known {
            people.insert((row.campaign_id, row.to_addr.to_lowercase()));
        }
    }
    out.into_iter()
        .map(|(key, (mut tally, people))| {
            tally.reached = people.len() as i64;
            (key, tally)
        })
        .collect()
}

/// Everything at once.
pub fn total(rows: &[SendRow]) -> Tally {
    tally(rows, |_| ()).remove(&()).unwrap_or_default()
}

/// Chart column heights as fractions of the picture height (`height`): the
/// highest takes the full height, a non-zero one is no lower than visible.
pub fn heights(values: &[i64], peak: i64, height: i64) -> Vec<i64> {
    let peak = peak.max(1);
    values.iter().map(|value| if *value <= 0 { 0 } else { (value * height / peak).max(2) }).collect()
}

// ── What the screen is built from ───────────────────────────────────────
//
// The screen is a list of blocks of three kinds: a row of tiles with numbers, a chart over
// time and a table. Tabs differ only in which blocks they
// hold; one template draws them, and the file export is built from the same
// blocks: the screen and the file cannot end up with different numbers.

/// Interface words and the language numbers are written in.
#[derive(Clone, Copy)]
pub struct Words<'a> {
    pub dict: &'a crate::when::Dict,
    pub locale: &'a str,
}

impl Words<'_> {
    pub fn get(&self, key: &str) -> String {
        self.dict.get(key).cloned().unwrap_or_default()
    }

    /// A number with thousands separators: "12 345" in Russian, "12,345" in English.
    pub fn num(&self, value: i64) -> String {
        grouped(value, self.locale)
    }
}

/// A number with thousands separators, as it is written in the interface language.
pub fn grouped(value: i64, locale: &str) -> String {
    let digits = value.unsigned_abs().to_string();
    // In Russian digit groups are separated by a non-breaking space: the number does not wrap.
    let (gap, _) = crate::i18n::number_marks(locale);
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if value < 0 {
        out.push('−');
    }
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(gap);
        }
        out.push(digit);
    }
    out
}

/// A tile: one number of the period and how it differs from the previous period.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Tile {
    pub key: &'static str,
    pub label: String,
    /// How the number is written on screen: "1,234", "34%", "3 h 10 min".
    pub value: String,
    /// The same as a number, for the export: pieces, percent, seconds.
    pub raw: i64,
    /// The same number for the previous period, if there was something to compare it with.
    pub was: Option<i64>,
    /// Zero is written quietly: a highlighted zero pulls the eye to where it is empty.
    pub zero: bool,
    /// There is no number at all: a dash on screen: there was nothing to count from.
    pub blank: bool,
    /// The change in digits and words: "+12%", "−5 pp". Empty means nothing to compare with.
    pub delta: String,
    /// Where it changed: `up`, `down`, `same` or empty.
    pub turn: &'static str,
    /// A small note: what the share was counted from.
    pub note: String,
}

fn delta_of(change: Change) -> (String, &'static str) {
    match change {
        Change::None => (String::new(), ""),
        Change::By(0) => ("0%".to_string(), "same"),
        // Growth by tens of times does not read as percent: "+4900%" is "×50".
        Change::By(by) if by >= 900 => (format!("×{}", (by + 100) / 100), "up"),
        Change::By(by) if by > 0 => (format!("+{by}%"), "up"),
        Change::By(by) => (format!("−{}%", -by), "down"),
    }
}

impl Tile {
    /// A count in pieces: how many now and how many there were.
    pub fn count(key: &'static str, label: String, now: i64, before: i64, words: &Words) -> Tile {
        let (delta, turn) = delta_of(change(now, before));
        Tile { key, label, value: words.num(now), raw: now, was: Some(before), zero: now == 0, blank: false, delta, turn, note: String::new() }
    }

    /// A count without comparison: what there is now, not what accumulated over the period.
    pub fn plain(key: &'static str, label: String, now: i64, words: &Words) -> Tile {
        Tile { key, label, value: words.num(now), raw: now, zero: now == 0, ..Tile::default() }
    }

    /// A share in percent. It is compared as a difference of shares, in percentage
    /// points: "it was 20%, it is 25%" is plus five points, not plus
    /// a quarter. Nothing to divide by gives a dash, not zero: "nobody opened"
    /// and "opens were not counted" are different things.
    pub fn share(key: &'static str, label: String, now: (i64, i64), before: (i64, i64), words: &Words) -> Tile {
        let (part, whole) = now;
        if whole <= 0 {
            return Tile { key, label, value: "—".to_string(), zero: true, blank: true, note: words.get("stats_no_data"), ..Tile::default() };
        }
        let rate = percent(part, whole);
        let (was, delta, turn) = if before.1 > 0 {
            let old = percent(before.0, before.1);
            let unit = words.get("stats_pp");
            let (delta, turn) = match rate - old {
                0 => (format!("0 {unit}"), "same"),
                by if by > 0 => (format!("+{by} {unit}"), "up"),
                by => (format!("−{} {unit}", -by), "down"),
            };
            (Some(old), delta, turn)
        } else {
            (None, String::new(), "")
        };
        // What the share was counted from goes as a note: "34%" of three emails and of
        // three thousand are different numbers.
        let note = format!("{} {} {}", words.num(part), words.get("stats_of"), words.num(whole));
        Tile { key, label, value: format!("{rate}%"), raw: rate, was, zero: part == 0, blank: false, delta, turn, note }
    }

    /// A duration: "3.2 h". Not a single measurement: a dash.
    pub fn time(key: &'static str, label: String, now: Option<i64>, before: Option<i64>, words: &Words) -> Tile {
        let Some(seconds) = now else {
            return Tile { key, label, value: "—".to_string(), zero: true, blank: true, note: words.get("stats_no_data"), ..Tile::default() };
        };
        let (delta, turn) = before.map(|old| delta_of(change(seconds, old))).unwrap_or_default();
        Tile { key, label, value: span_short(seconds, words), raw: seconds, was: before, zero: false, blank: false, delta, turn, note: String::new() }
    }

    /// The same tile with a note.
    pub fn noted(mut self, note: String) -> Tile {
        self.note = note;
        self
    }
}

/// A chart column in the picture.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Bar {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
    /// Which series the column belongs to: it is painted in that series' colour.
    pub tone: &'static str,
}

/// One chart division: a day, a week, a month or an hour.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Slot {
    /// The label under the division.
    pub label: String,
    /// Whether the label is written on the axis: on thirty divisions not all will fit.
    pub tick: bool,
    /// The line the division reads as: "Oct 9 · received 12 · written 3".
    pub read: String,
    /// What the division is called in the export: the date of its start or the hour.
    pub name: String,
    /// Where the division stands in the picture: the zone a finger hits.
    pub x: i64,
    pub bars: Vec<Bar>,
    /// The series numbers, in the same order as the series labels.
    pub values: Vec<i64>,
}

/// A series label.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Legend {
    pub label: String,
    pub tone: &'static str,
}

/// A chart over time.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Chart {
    pub key: &'static str,
    pub title: String,
    pub legend: Vec<Legend>,
    pub slots: Vec<Slot>,
    /// The picture size in its own units.
    pub width: i64,
    pub height: i64,
    /// What is written under the chart while no division is selected: the peak.
    pub rest: String,
    /// Nothing happened during the period: there is nothing to draw.
    pub empty: bool,
    /// How much space the block takes on the board: `full`, `wide`, `side`, `half`.
    pub span: &'static str,
}

/// A chart series.
#[derive(Debug, Clone)]
pub struct Series {
    pub label: String,
    /// `base` is the main volume, `mark` what is looked at, `ink`
    /// a third series, `bad` trouble.
    pub tone: &'static str,
    pub values: Vec<i64>,
}

/// How the series stand in one division.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Side by side: the series are different things of one scale (received and written).
    Side,
    /// On top of each other: the series are parts of a whole (in the inbox, in spam, missed).
    Stack,
}

/// Which divisions are labelled on the axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ticks {
    /// As many as fit: the last division always, and from it with an even step.
    Auto,
    /// Every `n`-th from the start: hours of the day 0, 6, 12, 18.
    Every(usize),
}

/// A chart division before the numbers are laid on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    /// The label on the axis: short: there are many of them there.
    pub label: String,
    /// What the division is called in the line under the chart: a week by both edges.
    pub read: String,
    /// What it is called in the export: the start date or the hour.
    pub name: String,
}

impl Mark {
    /// A division called the same everywhere.
    pub fn plain(label: String, name: String) -> Mark {
        Mark { read: label.clone(), label, name }
    }
}

/// A series label in the middle of a line: lowercase. An abbreviation of
/// capitals ("DMARC") stays as is.
fn inline(label: &str) -> String {
    let mut letters = label.chars();
    match (letters.next(), letters.next()) {
        (Some(first), Some(second)) if !second.is_uppercase() => first.to_lowercase().chain(std::iter::once(second)).chain(letters).collect(),
        _ => label.to_string(),
    }
}

/// The division width and the picture height in picture units.
const SLOT: i64 = 100;
const PLOT: i64 = 100;

/// How many labels fit on the axis.
const TICKS_MAX: usize = 6;

/// Builds a chart: spreads the series over divisions and computes the columns.
pub fn chart(key: &'static str, title: String, marks: &[Mark], series: &[Series], mode: Mode, ticks: Ticks, words: &Words) -> Chart {
    let count = marks.len();
    // The more divisions, the denser the columns stand: on seven days they
    // need air, on thirty air would eat the columns themselves.
    let group = if count <= 8 { 56 } else if count <= 16 { 64 } else { 72 };
    let value = |serie: &Series, index: usize| serie.values.get(index).copied().unwrap_or(0).max(0);
    let whole = |index: usize| series.iter().map(|serie| value(serie, index)).sum::<i64>();
    let peak = match mode {
        Mode::Stack => (0..count).map(whole).max().unwrap_or(0),
        Mode::Side => series.iter().flat_map(|serie| (0..count).map(move |index| value(serie, index))).max().unwrap_or(0),
    };
    let step = match ticks {
        Ticks::Every(step) => step.max(1),
        // A week is labelled entirely; further on, as many labels as fit.
        Ticks::Auto if count <= 8 => 1,
        Ticks::Auto => count.div_ceil(TICKS_MAX),
    };

    let mut slots = Vec::with_capacity(count);
    for (index, mark) in marks.iter().enumerate() {
        let left = index as i64 * SLOT + (SLOT - group) / 2;
        let values: Vec<i64> = series.iter().map(|serie| value(serie, index)).collect();
        let tall = heights(&values, peak, PLOT);
        let mut bars = Vec::new();
        let mut floor = PLOT;
        for (n, serie) in series.iter().enumerate() {
            if tall[n] == 0 {
                continue;
            }
            let (x, w, y, h) = match mode {
                Mode::Side => {
                    let gap = 4;
                    let w = (group - gap * (series.len() as i64 - 1)) / series.len() as i64;
                    (left + n as i64 * (w + gap), w, PLOT - tall[n], tall[n])
                }
                Mode::Stack => {
                    // The parts stand on top of each other from the bottom up. The smallest
                    // is drawn no lower than visible, and on a tall column the sum
                    // may go beyond the picture: the top part then gives way.
                    let top = (floor - tall[n]).max(0);
                    let part = (left, group, top, floor - top);
                    floor = top;
                    part
                }
            };
            if h > 0 {
                bars.push(Bar { x, y, w, h, tone: serie.tone });
            }
        }
        let mut read = mark.read.clone();
        for (n, serie) in series.iter().enumerate() {
            read.push_str(&format!(" · {} {}", inline(&serie.label), words.num(values[n])));
        }
        let tick = match ticks {
            Ticks::Every(_) => index % step == 0,
            Ticks::Auto => (count - 1 - index) % step == 0,
        };
        slots.push(Slot { label: mark.label.clone(), tick, read, name: mark.name.clone(), x: index as i64 * SLOT, bars, values });
    }

    // The peak is the division with the most of the main series; of equal ones, the last.
    let lead = |slot: &Slot| if mode == Mode::Stack { slot.values.iter().sum::<i64>() } else { slot.values.first().copied().unwrap_or(0) };
    let rest = slots
        .iter()
        .max_by_key(|slot| lead(slot))
        .filter(|slot| lead(slot) > 0)
        .map(|slot| format!("{}: {}", words.get("stats_peak"), slot.read))
        .unwrap_or_default();

    Chart {
        key,
        title,
        legend: series.iter().map(|serie| Legend { label: serie.label.clone(), tone: serie.tone }).collect(),
        width: count.max(1) as i64 * SLOT,
        height: PLOT,
        rest,
        empty: peak == 0,
        slots,
        span: "full",
    }
}

impl Chart {
    /// The same chart in another place on the board.
    pub fn at(mut self, span: &'static str) -> Chart {
        self.span = span;
        self
    }
}

/// Chart divisions from the period's columns.
///
/// A day is labelled with a number and month. A week on the axis by the day of its start, and
/// in the line under the chart by both edges: "Sep 28 – Oct 4". A month by its
/// name; the year stands at the first division and at January: it shows where
/// one year ends and another begins.
pub fn marks(buckets: &[Bucket], dict: &crate::when::Dict) -> Vec<Mark> {
    let list = |key: &str| -> Vec<String> { dict.get(key).map(|list| list.split(',').map(|word| word.trim().to_string()).collect()).unwrap_or_default() };
    let (short, names) = (list("months_short"), list("months_name"));
    let month = |date: NaiveDate| short.get(date.month0() as usize).cloned().unwrap_or_default();
    // What the period is divided by is visible from the longest division: the edge ones
    // may be shorter: a month started from the middle is still a month.
    let longest = buckets.iter().map(|bucket| bucket.to - bucket.from).max().unwrap_or(1);
    buckets
        .iter()
        .enumerate()
        .map(|(index, bucket)| {
            let (start, end) = (date_of(bucket.from), date_of(bucket.to - 1));
            let day = format!("{} {}", crate::when::day_of_month(dict, start.day()), month(start));
            let (label, read) = if longest > 7 {
                let label = if index == 0 || start.month() == 1 { format!("{} {}", month(start), start.year()) } else { month(start) };
                (label, format!("{} {}", names.get(start.month0() as usize).cloned().unwrap_or_default(), start.year()))
            } else if longest > 1 && end > start {
                let read = format!("{day} — {} {}", crate::when::day_of_month(dict, end.day()), month(end));
                (day, read)
            } else {
                (day.clone(), day)
            };
            Mark { label, read, name: start.format("%Y-%m-%d").to_string() }
        })
        .collect()
}

/// A table cell.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Cell {
    pub text: String,
    /// A number without formatting, for the export.
    pub raw: String,
    /// Zero or a dash: written quietly.
    pub quiet: bool,
}

impl Cell {
    pub fn count(value: i64, words: &Words) -> Cell {
        Cell { text: words.num(value), raw: value.to_string(), quiet: value == 0 }
    }

    /// A duration: "3.2 h"; in the export, seconds. No measurements: a dash.
    pub fn time(seconds: Option<i64>, words: &Words) -> Cell {
        match seconds {
            Some(seconds) => Cell { text: span_short(seconds, words), raw: seconds.to_string(), quiet: false },
            None => Cell { text: "—".to_string(), raw: String::new(), quiet: true },
        }
    }

    /// A share: "34%". Nothing to divide by: a dash.
    pub fn share(part: i64, whole: i64) -> Cell {
        if whole <= 0 {
            return Cell { text: "—".to_string(), raw: String::new(), quiet: true };
        }
        let rate = percent(part, whole);
        Cell { text: format!("{rate}%"), raw: rate.to_string(), quiet: part == 0 }
    }
}

/// A table row.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    /// A second, quiet line under the name: the address under the name.
    pub note: String,
    /// Where the row leads. Empty means nowhere.
    pub href: String,
    /// The length of the bar under the name, 0…100: the share of the biggest row.
    pub share: i64,
    pub cells: Vec<Cell>,
}

/// A table: a title and numbers by column.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Table {
    pub key: &'static str,
    pub title: String,
    /// An explanation under the heading: how this number is obtained.
    pub hint: String,
    /// The label of the first column and the labels of the numeric ones.
    pub name: String,
    pub cols: Vec<String>,
    pub rows: Vec<Row>,
    /// What to write when there are no rows.
    pub empty: String,
    /// A link to the section the numbers come from.
    pub more: String,
    pub more_label: String,
    /// Whether to draw a share bar under the name.
    pub bars: bool,
    pub span: &'static str,
}

impl Table {
    /// Gives rows bars: the share of the first number of the biggest row.
    pub fn with_bars(mut self) -> Table {
        let value = |row: &Row| row.cells.first().and_then(|cell| cell.raw.parse::<i64>().ok()).unwrap_or(0);
        let peak = self.rows.iter().map(value).max().unwrap_or(0);
        for row in &mut self.rows {
            row.share = if peak > 0 { (value(row) * 100 / peak).clamp(if value(row) > 0 { 1 } else { 0 }, 100) } else { 0 };
        }
        self.bars = true;
        self
    }
}

/// A row of tiles.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Tiles {
    pub key: &'static str,
    pub title: String,
    pub tiles: Vec<Tile>,
}

/// An empty space: a section that has not been used yet.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Note {
    pub key: &'static str,
    pub title: String,
    pub hint: String,
    pub href: String,
    pub action: String,
}

/// A screen block.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "is", rename_all = "lowercase")]
pub enum Block {
    Tiles(Tiles),
    Chart(Chart),
    Table(Table),
    Note(Note),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict() -> crate::when::Dict {
        [
            ("months_short", "янв,фев,мар,апр,мая,июн,июл,авг,сен,окт,ноя,дек"),
            ("months_name", "Январь,Февраль,Март,Апрель,Май,Июнь,Июль,Август,Сентябрь,Октябрь,Ноябрь,Декабрь"),
            ("stats_unit_min", "мин"),
            ("stats_unit_hour", "ч"),
            ("stats_unit_day", "дн"),
        ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn day(y: i32, m: u32, d: u32) -> i64 {
        day_of(NaiveDate::from_ymd_opt(y, m, d).unwrap())
    }

    #[test]
    fn a_period_is_divided_into_days_weeks_and_months() {
        let today = day(2026, 10, 11);
        let week = buckets(7, today);
        assert_eq!((week.len(), week[0].clone(), week[6].clone()), (7, Bucket { from: today - 6, to: today - 5 }, Bucket { from: today, to: today + 1 }));
        assert_eq!(buckets(30, today).len(), 30);
        assert_eq!((day_words(today, &dict()), day_words(today - 10, &dict())), ("11 окт".to_string(), "1 окт".to_string()));

        // A quarter is thirteen weeks: the last ends today, the first
        // starts at the beginning of the period and is therefore a day shorter; no gaps or overlaps.
        let quarter = buckets(90, today);
        assert_eq!((quarter.len(), quarter.last().unwrap().to, quarter[0].from), (13, today + 1, today - 89));
        assert!(quarter.windows(2).all(|pair| pair[0].to == pair[1].from) && quarter[1..].iter().all(|b| b.to - b.from == 7));
        assert_eq!(quarter.iter().map(|b| b.to - b.from).sum::<i64>(), 90);

        // A year is calendar months: the first started at the beginning of the period, the last ends today.
        let year = buckets(365, today);
        assert_eq!((year.len(), year[0].from, year.last().unwrap().to), (13, today - 364, today + 1));
        assert_eq!((year[1].from, year[1].to), (day(2025, 11, 1), day(2025, 12, 1)));
        assert_eq!(year.last().unwrap().from, day(2026, 10, 1));
        assert!(year.windows(2).all(|pair| pair[0].to == pair[1].from));

        // A day is called the same on the axis and in the line under the chart.
        let days = marks(&week, &dict());
        assert_eq!(days[6], Mark { label: "11 окт".into(), read: "11 окт".into(), name: "2026-10-11".into() });
        // A week on the axis by its start day, in the line by both edges; the first is shorter.
        let weeks = marks(&quarter, &dict());
        assert_eq!(weeks[12], Mark { label: "5 окт".into(), read: "5 окт — 11 окт".into(), name: "2026-10-05".into() });
        assert_eq!((weeks[0].label.as_str(), weeks[0].read.as_str()), ("14 июл", "14 июл — 19 июл"));
        // A month by name; the year at the first division and at January.
        let months = marks(&year, &dict());
        assert_eq!(months[0], Mark { label: "окт 2025".into(), read: "Октябрь 2025".into(), name: "2025-10-12".into() });
        assert_eq!((months[1].label.as_str(), months[3].label.as_str(), months[12].label.as_str()), ("ноя", "янв 2026", "окт"));
        assert_eq!(months[12].read, "Октябрь 2026");
    }

    #[test]
    fn a_per_day_count_falls_into_columns() {
        let today = day(2026, 10, 11);
        let by_day: ByDay = vec![(today, 3), (today - 1, 2), (today - 7, 5), (today - 100, 9), (today + 1, 4)];
        assert_eq!(fold(&buckets(7, today), &by_day), vec![0, 0, 0, 0, 0, 2, 3]);
        // By weeks: today's one: five from seven days ago no longer fit in it.
        let weeks = fold(&buckets(90, today), &by_day);
        assert_eq!((weeks[12], weeks[11], weeks.iter().sum::<i64>()), (5, 5, 10));
        // A hundred days ago is already beyond the period: it counts in no column.
        assert_eq!(fold(&buckets(90, today), &vec![(today - 89, 1), (today - 90, 7)]).iter().sum::<i64>(), 1);
        assert_eq!(heights(&[0, 1, 50, 100], 100, 100), vec![0, 2, 50, 100]);
        assert_eq!(heights(&[0, 0], 0, 100), vec![0, 0]);
    }

    #[test]
    fn the_median_the_share_and_comparison_with_the_past() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[5]), Some(5));
        assert_eq!(median(&[9, 1, 5, 100_000]), Some(5));
        assert_eq!(median(&[3, 1, 2]), Some(2));
        assert_eq!((percent(1, 3), percent(2, 3), percent(5, 0), percent(0, 7), percent(7, 7)), (33, 67, 0, 0, 100));
        assert_eq!(change(150, 100), Change::By(50));
        assert_eq!(change(50, 100), Change::By(-50));
        assert_eq!(change(100, 100), Change::By(0));
        assert_eq!(change(2, 3), Change::By(-33));
        assert_eq!(change(5, 0), Change::None);
    }

    #[test]
    fn a_duration_is_written_in_digits_and_short_words() {
        let said = |seconds| span_words(seconds, &dict());
        assert_eq!(said(20), "1 мин");
        assert_eq!(said(40 * 60), "40 мин");
        assert_eq!(said(3600), "1 ч");
        assert_eq!(said(3 * 3600 + 10 * 60), "3 ч 10 мин");
        assert_eq!(said(24 * 3600), "1 дн");
        assert_eq!(said(52 * 3600), "2 дн 4 ч");
    }

    #[test]
    fn the_service_is_recognised_by_address() {
        for (address, service) in [
            ("ivan@gmail.com", "gmail"), ("Ivan@GoogleMail.com", "gmail"), ("a@outlook.com", "outlook"), ("a@hotmail.co.uk", "outlook"),
            ("a@live.ru", "outlook"), ("a@yahoo.com", "yahoo"), ("a@yandex.ru", "yandex"), ("a@yandex.kz", "yandex"), ("a@ya.ru", "yandex"),
            ("a@mail.ru", "mailru"), ("a@bk.ru", "mailru"), ("a@icloud.com", "icloud"), ("a@proton.me", "proton"),
            ("a@yahoo.co.jp", "yahoo"), ("a@yandex.com.tr", "yandex"),
            ("boss@fornax.org", "own"), ("a@gmail.com.evil.example", "own"), ("a@outlook-mail.example", "own"), ("a@outlook.evil.example", "own"),
            ("a@mail.yandex.example.org", "own"), ("garbage", "own"), ("", "own"),
        ] {
            assert_eq!(service_of(address), service, "{address}");
        }
        assert!(SERVICES.contains(&"own") && SERVICES.iter().all(|s| SERVICES.iter().filter(|x| x == &s).count() == 1));
    }

    #[test]
    fn outreach_emails_are_summarised_by_any_attribute() {
        let row = |step, opened, answered, track| SendRow {
            campaign_id: 1,
            step,
            variant: 0,
            account_id: 1,
            to_addr: "a@gmail.com".into(),
            subject: "Subject".into(),
            sent_at: 0,
            bounced: false,
            opened,
            clicked: false,
            answered,
            positive: answered,
            track_opens: track,
            track_clicks: false,
            known: true,
        };
        let rows = vec![row(1, true, false, true), row(1, false, true, true), row(2, true, true, false), SendRow { bounced: true, ..row(2, false, false, true) }];
        let steps = tally(&rows, |r| r.step);
        // Both first emails went to one address of one campaign: one person.
        assert_eq!(steps[&1], Tally { sent: 2, opened: 1, seen: 2, answered: 1, positive: 1, reached: 1, ..Default::default() });
        // Opens are counted only where they were counted: an email without counting does not dilute the share.
        assert_eq!(steps[&2], Tally { sent: 2, bounced: 1, opened: 0, seen: 1, answered: 1, positive: 1, reached: 1, ..Default::default() });
        let all = total(&rows);
        assert_eq!((all.sent, all.delivered(), all.answered, all.seen, all.linked, all.reached), (4, 3, 2, 3, 0, 1));
        assert_eq!(tally(&rows, |r| service_of(&r.to_addr))["gmail"].sent, 4);
        assert_eq!(total(&[]), Tally::default());

        // People are counted by address in a campaign: the same address in another
        // campaign is another conversation, and an email that bounced reached
        // nobody.
        let other = |campaign_id, to: &str, bounced| SendRow { campaign_id, to_addr: to.into(), bounced, ..row(1, false, false, false) };
        let people = total(&[other(1, "a@x.test", false), other(1, "A@x.test", false), other(2, "a@x.test", false), other(1, "b@x.test", true), other(1, "c@x.test", false)]);
        assert_eq!((people.sent, people.reached), (5, 3));
        // The recipient was deleted together with the campaign: the email left, but they are not among the people.
        let gone = total(&[other(1, "a@x.test", false), SendRow { known: false, campaign_id: 0, ..other(0, "z@x.test", false) }]);
        assert_eq!((gone.sent, gone.reached), (2, 1));
    }

    fn words(dict: &crate::when::Dict) -> Words<'_> {
        Words { dict, locale: "ru" }
    }

    fn full_dict() -> crate::when::Dict {
        let mut dict = dict();
        for (key, value) in [("stats_of", "из"), ("stats_pp", "п. п."), ("stats_peak", "Пик"), ("stats_no_data", "нет данных")] {
            dict.insert(key.to_string(), value.to_string());
        }
        dict
    }

    #[test]
    fn a_number_is_written_with_digit_groups_in_the_interface_language() {
        assert_eq!(grouped(0, "ru"), "0");
        assert_eq!(grouped(999, "ru"), "999");
        assert_eq!(grouped(1000, "ru"), "1\u{a0}000");
        assert_eq!(grouped(1_234_567, "ru"), "1\u{a0}234\u{a0}567");
        assert_eq!(grouped(1_234_567, "en"), "1,234,567");
        assert_eq!(grouped(-12_345, "en"), "−12,345");
    }

    #[test]
    fn a_tile_compares_a_number_with_the_previous_period() {
        let dict = full_dict();
        let w = words(&dict);
        let seen = |tile: &Tile| (tile.value.clone(), tile.raw, tile.was, tile.delta.clone(), tile.turn);

        assert_eq!(seen(&Tile::count("came", "Пришло".into(), 1500, 1000, &w)), ("1\u{a0}500".into(), 1500, Some(1000), "+50%".into(), "up"));
        assert_eq!(seen(&Tile::count("came", "Пришло".into(), 50, 100, &w)), ("50".into(), 50, Some(100), "−50%".into(), "down"));
        assert_eq!(seen(&Tile::count("came", "Пришло".into(), 100, 100, &w)), ("100".into(), 100, Some(100), "0%".into(), "same"));
        // The previous period is empty: nothing to compare with, and there is no change.
        assert_eq!(seen(&Tile::count("came", "Пришло".into(), 5, 0, &w)), ("5".into(), 5, Some(0), String::new(), ""));
        // Growth by tens of times is written as a multiple: "+4900%" does not read.
        assert_eq!(Tile::count("came", "Пришло".into(), 5000, 100, &w).delta, "×50");
        assert!(Tile::count("came", "Пришло".into(), 0, 7, &w).zero && !Tile::count("came", "Пришло".into(), 1, 7, &w).zero);
        // A "for now" number is not compared with the past at all.
        let plain = Tile::plain("active", "Подписано".into(), 20, &w);
        assert_eq!((plain.was, plain.delta.as_str()), (None, ""));
        assert_eq!(plain.noted("из них спят 3".into()).note, "из них спят 3");

        // A share is compared as a difference of shares, and the note says what it is from.
        let share = Tile::share("opened", "Открыли".into(), (25, 100), (20, 100), &w);
        assert_eq!((seen(&share), share.note.as_str()), (("25%".into(), 25, Some(20), "+5 п. п.".into(), "up"), "25 из 100"));
        assert_eq!(Tile::share("opened", "Открыли".into(), (10, 100), (20, 100), &w).delta, "−10 п. п.");
        assert_eq!(Tile::share("opened", "Открыли".into(), (20, 100), (2, 10), &w).delta, "0 п. п.");
        let fresh = Tile::share("opened", "Открыли".into(), (0, 40), (0, 0), &w);
        assert_eq!((fresh.value.as_str(), fresh.was, fresh.delta.as_str(), fresh.zero, fresh.blank), ("0%", None, "", true, false));
        // Nothing to divide by: a dash, not "zero opened".
        let none = Tile::share("opened", "Открыли".into(), (0, 0), (5, 10), &w);
        assert_eq!((none.value.as_str(), none.blank, none.zero, none.was, none.note.as_str()), ("—", true, true, None, "нет данных"));

        // A duration in one unit; no measurements: a dash.
        let time = Tile::time("reply", "Время ответа".into(), Some(3 * 3600 + 12 * 60), Some(2 * 3600), &w);
        assert_eq!(seen(&time), ("3,2 ч".into(), 11_520, Some(7200), "+60%".into(), "up"));
        let never = Tile::time("reply", "Время ответа".into(), None, Some(60), &w);
        assert_eq!((never.value.as_str(), never.blank, never.delta.as_str()), ("—", true, ""));
        assert_eq!(Tile::time("reply", "Время ответа".into(), Some(600), None, &w).delta, "");
    }

    #[test]
    fn a_tile_duration_is_written_in_one_unit() {
        let dict = full_dict();
        let said = |seconds| span_short(seconds, &words(&dict));
        assert_eq!(said(20), "1 мин");
        assert_eq!(said(47 * 60), "47 мин");
        assert_eq!(said(3600), "1 ч");
        assert_eq!(said(3 * 3600 + 12 * 60), "3,2 ч");
        assert_eq!(said(23 * 3600 + 58 * 60), "24 ч");
        assert_eq!(said(86_400), "1 дн");
        assert_eq!(said(36 * 3600), "1,5 дн");
        assert_eq!(said(4 * 86_400 + 23 * 3600), "5 дн");
        assert_eq!(span_short(3 * 3600 + 12 * 60, &Words { dict: &dict, locale: "en" }), "3.2 ч");
    }

    fn marks_of(labels: &[&str]) -> Vec<Mark> {
        labels.iter().map(|label| Mark::plain(label.to_string(), format!("2026-10-{label}"))).collect()
    }

    #[test]
    fn a_chart_puts_series_side_by_side_and_reads_as_a_line() {
        let dict = full_dict();
        let w = words(&dict);
        let series = [
            Series { label: "Пришло".into(), tone: "base", values: vec![10, 0, 1200] },
            Series { label: "DMARC прошло".into(), tone: "mark", values: vec![240, 0, 1200] },
        ];
        let chart = chart("flow", "Поток".into(), &marks_of(&["09", "10", "11"]), &series, Mode::Side, Ticks::Auto, &w);
        assert_eq!((chart.width, chart.height, chart.empty, chart.span), (300, 100, false, "full"));
        assert_eq!(chart.legend, vec![Legend { label: "Пришло".into(), tone: "base" }, Legend { label: "DMARC прошло".into(), tone: "mark" }]);

        // The first division: the columns stand side by side, the height is from the biggest
        // number on the chart; the smallest non-zero is still visible.
        assert_eq!(
            chart.slots[0].bars,
            vec![Bar { x: 22, y: 98, w: 26, h: 2, tone: "base" }, Bar { x: 52, y: 80, w: 26, h: 20, tone: "mark" }]
        );
        // The zero division is empty but takes its place.
        assert!(chart.slots[1].bars.is_empty() && chart.slots[1].x == 100 && chart.slots[1].values == vec![0, 0]);
        assert_eq!(chart.slots[2].bars, vec![Bar { x: 222, y: 0, w: 26, h: 100, tone: "base" }, Bar { x: 252, y: 0, w: 26, h: 100, tone: "mark" }]);

        // The division line: the series label in lowercase, an abbreviation as is,
        // numbers with digit groups. Under the chart stands the main series' peak.
        assert_eq!(chart.slots[2].read, "11 · пришло 1\u{a0}200 · DMARC прошло 1\u{a0}200");
        assert_eq!(chart.rest, "Пик: 11 · пришло 1\u{a0}200 · DMARC прошло 1\u{a0}200");
        assert_eq!(chart.slots.iter().map(|slot| (slot.tick, slot.name.as_str())).collect::<Vec<_>>(), vec![(true, "2026-10-09"), (true, "2026-10-10"), (true, "2026-10-11")]);
        assert_eq!(chart.clone().at("wide").span, "wide");

        // Nothing happened: there is nothing to draw.
        let quiet = super::chart("flow", "Поток".into(), &marks_of(&["09", "10"]), &[Series { label: "Пришло".into(), tone: "base", values: vec![0, 0] }], Mode::Side, Ticks::Auto, &w);
        assert!(quiet.empty && quiet.rest.is_empty() && quiet.slots.iter().all(|slot| slot.bars.is_empty()));
    }

    #[test]
    fn parts_of_a_whole_stack_on_each_other() {
        let dict = full_dict();
        let w = words(&dict);
        let series = [
            Series { label: "Во входящих".into(), tone: "mark", values: vec![3, 1] },
            Series { label: "В спаме".into(), tone: "bad", values: vec![1, 0] },
        ];
        let chart = chart("probes", "Проверки".into(), &marks_of(&["10", "11"]), &series, Mode::Stack, Ticks::Auto, &w);
        // The height is from the tallest whole: three and one make four.
        assert_eq!(chart.slots[0].bars, vec![Bar { x: 22, y: 25, w: 56, h: 75, tone: "mark" }, Bar { x: 22, y: 0, w: 56, h: 25, tone: "bad" }]);
        assert_eq!(chart.slots[1].bars, vec![Bar { x: 122, y: 75, w: 56, h: 25, tone: "mark" }]);
        assert_eq!(chart.rest, "Пик: 10 · во входящих 3 · в спаме 1");
    }

    #[test]
    fn not_all_divisions_are_labelled_on_the_axis() {
        let dict = full_dict();
        let w = words(&dict);
        let ticks = |count: usize, ticks: Ticks| {
            let marks: Vec<Mark> = (0..count).map(|n| Mark::plain(n.to_string(), n.to_string())).collect();
            let series = [Series { label: "Писем".into(), tone: "base", values: vec![1; count] }];
            chart("x", "x".into(), &marks, &series, Mode::Side, ticks, &w).slots.iter().enumerate().filter(|(_, slot)| slot.tick).map(|(n, _)| n).collect::<Vec<_>>()
        };
        // A week: all seven; a month: six, and the last day always among them.
        assert_eq!(ticks(7, Ticks::Auto), vec![0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(ticks(30, Ticks::Auto), vec![4, 9, 14, 19, 24, 29]);
        assert_eq!(ticks(13, Ticks::Auto), vec![0, 3, 6, 9, 12]);
        // Hours of the day: from midnight every six.
        assert_eq!(ticks(24, Ticks::Every(6)), vec![0, 6, 12, 18]);
    }

    #[test]
    fn table_bars_are_measured_from_the_biggest_row() {
        let dict = full_dict();
        let w = words(&dict);
        let row = |count: i64| Row { cells: vec![Cell::count(count, &w), Cell::share(count, 400)], ..Row::default() };
        let table = Table { rows: vec![row(200), row(50), row(0), row(1)], ..Table::default() }.with_bars();
        // One out of two hundred is less than a bar step, but not zero: it is visible.
        assert_eq!((table.bars, table.rows.iter().map(|row| row.share).collect::<Vec<_>>()), (true, vec![100, 25, 0, 1]));
        assert!(Table::default().with_bars().rows.is_empty());

        assert_eq!(Cell::count(12_000, &w), Cell { text: "12\u{a0}000".into(), raw: "12000".into(), quiet: false });
        assert_eq!(Cell::share(1, 3), Cell { text: "33%".into(), raw: "33".into(), quiet: false });
        assert_eq!(Cell::share(0, 3), Cell { text: "0%".into(), raw: "0".into(), quiet: true });
        // Nothing to divide by: a dash and an empty field in the export.
        assert_eq!(Cell::share(0, 0), Cell { text: "—".into(), raw: String::new(), quiet: true });
        // A duration on screen in words, in the export in seconds.
        assert_eq!(Cell::time(Some(5400), &w), Cell { text: "1,5 ч".into(), raw: "5400".into(), quiet: false });
        assert_eq!(Cell::time(None, &w), Cell { text: "—".into(), raw: String::new(), quiet: true });
    }
}
