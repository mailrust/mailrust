// SPDX-License-Identifier: AGPL-3.0-only
//! A search query in words, as in Gmail.
//!
//! `from:olga has:attachment older_than:7d invoice`: refinements are typed
//! right in the line, without opening the panel with fields. A person coming from
//! Gmail does this without thinking, and the line must understand them.
//!
//! Here is only the parsing: the line turns into conditions, and what to do
//! with them is up to search. Only a known word before a colon counts as
//! an operator: "10:30" and "re:" stay ordinary words. A value
//! that did not parse ("older_than:yesterday") also stays words:
//! better to search for what was typed than to silently throw it away.
//!
//! Operators are understood in English, as in Gmail, and also in Russian: the Russian
//! words for from, to, subject, in, label, file, before and after.

use chrono::{NaiveDate, TimeZone};

use crate::when::Local;

/// Where to search: `in:`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
    /// Everywhere, including trash and spam.
    Anywhere,
}

/// A parsed query.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Asked {
    /// Everything that is not an operator: words, "quoted phrases" and `OR` between them,
    /// as typed, for full-text search.
    pub words: String,
    /// Words with a minus sign: emails with them must not be in the answer.
    pub exclude: Vec<String>,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    /// A word from an attachment name.
    pub filename: String,
    /// A label name.
    pub label: String,
    pub place: Option<Place>,
    pub has_attachment: bool,
    /// `Some(false)` means unread only, `Some(true)` read only.
    pub read: Option<bool>,
    pub flagged: bool,
    /// Only from conversations the person set to be ignored.
    pub muted: bool,
    /// Not earlier and not later, in seconds.
    pub since: Option<i64>,
    pub until: Option<i64>,
    /// The email size in bytes: larger and smaller.
    pub larger: Option<i64>,
    pub smaller: Option<i64>,
}

#[cfg(test)]
impl Asked {
    /// Whether refinements were typed, or only words.
    pub fn has_operators(&self) -> bool {
        let plain = Asked { words: self.words.clone(), ..Default::default() };
        *self != plain
    }
}

/// Cuts a line into pieces by spaces without breaking quotes: `from:"Olga V"`
/// and `"exact phrase"` stay whole.
fn pieces(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut now = String::new();
    let mut quoted = false;

    for c in input.chars() {
        match c {
            '"' | '«' | '»' | '“' | '”' => {
                quoted = !quoted;
                now.push('"');
            }
            c if c.is_whitespace() && !quoted => {
                if !now.is_empty() {
                    out.push(std::mem::take(&mut now));
                }
            }
            c => now.push(c),
        }
    }
    if !now.is_empty() {
        out.push(now);
    }
    out
}

fn unquoted(value: &str) -> String {
    value.replace('"', "").trim().to_string()
}

/// A period in words: `7d`, `2w`, `3m`, `1y`, and the same with Russian unit
/// letters. A number without a letter means days.
fn period(raw: &str) -> Option<i64> {
    let raw = raw.trim().to_lowercase();
    let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    let count: i64 = digits.parse().ok().filter(|n| *n > 0 && *n < 100_000)?;
    let unit = raw[digits.len()..].trim();
    let days = match unit {
        "" | "d" | "д" | "day" | "days" => 1,
        "w" | "н" | "week" | "weeks" => 7,
        "m" | "м" | "month" | "months" => 30,
        "y" | "г" | "year" | "years" => 365,
        _ => return None,
    };
    Some(count * days * 86_400)
}

/// A day: `2026/10/01`, `2026-10-01`, `01.10.2026`. Returns its start in
/// the person's zone.
fn day(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let date = ["%Y/%m/%d", "%Y-%m-%d", "%d.%m.%Y"]
        .iter()
        .find_map(|format| NaiveDate::parse_from_str(raw, format).ok())?;
    let start = date.and_hms_opt(0, 0, 0)?;
    Local.from_local_datetime(&start).earliest().map(|at| at.timestamp())
}

/// A size: `500`, `200K`, `5M`, `1G`, and with Russian letters.
fn size(raw: &str) -> Option<i64> {
    let raw = raw.trim().to_lowercase();
    let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    let count: i64 = digits.parse().ok()?;
    let unit = raw[digits.len()..].trim().trim_end_matches(['b', 'б']);
    let times = match unit {
        "" => 1,
        "k" | "к" => 1024,
        "m" | "м" => 1024 * 1024,
        "g" | "г" => 1024 * 1024 * 1024,
        _ => return None,
    };
    Some(count * times)
}

fn place(raw: &str) -> Option<Place> {
    Some(match raw.to_lowercase().as_str() {
        "inbox" | "входящие" => Place::Inbox,
        "sent" | "отправленные" => Place::Sent,
        "drafts" | "draft" | "черновики" => Place::Drafts,
        "trash" | "bin" | "корзина" => Place::Trash,
        "spam" | "junk" | "спам" => Place::Junk,
        "archive" | "архив" => Place::Archive,
        "anywhere" | "all" | "везде" | "всё" | "все" => Place::Anywhere,
        _ => return None,
    })
}

/// Parses a search line. `now` is the current time in seconds: "older than a week"
/// and "newer than two days" are counted from it.
pub fn parse(input: &str, now: i64) -> Asked {
    let mut asked = Asked::default();
    let mut words: Vec<String> = Vec::new();

    for piece in pieces(input) {
        // A minus before a word excludes it. A lone minus and a hyphen inside
        // a word ("e-mail") do not count as exclusion.
        if let Some(rest) = piece.strip_prefix('-') {
            let word = unquoted(rest);
            if !word.is_empty() && !rest.contains(':') {
                asked.exclude.push(word);
                continue;
            }
        }

        let Some((key, value)) = piece.split_once(':') else {
            words.push(piece);
            continue;
        };
        let value = unquoted(value);
        // A word with a colon at the end ("Re:") is not an operator.
        if value.is_empty() {
            words.push(piece);
            continue;
        }

        let taken = match key.to_lowercase().as_str() {
            "from" | "от" => { asked.from = value.clone(); true }
            "to" | "кому" => { asked.to = value.clone(); true }
            "cc" | "копия" => { asked.cc = value.clone(); true }
            "subject" | "тема" => { asked.subject = value.clone(); true }
            "filename" | "файл" => { asked.filename = value.clone(); true }
            "label" | "метка" => { asked.label = value.clone(); true }
            "has" | "есть" => match value.to_lowercase().as_str() {
                "attachment" | "attachments" | "file" | "files" | "вложение" | "вложения" | "файл" | "файлы" => {
                    asked.has_attachment = true;
                    true
                }
                _ => false,
            },
            "is" => match value.to_lowercase().as_str() {
                "unread" | "непрочитано" | "непрочитанные" | "новые" => { asked.read = Some(false); true }
                "read" | "прочитано" | "прочитанные" => { asked.read = Some(true); true }
                "starred" | "flagged" | "помечено" | "помеченные" | "флаг" => { asked.flagged = true; true }
                "muted" | "игнор" => { asked.muted = true; true }
                _ => false,
            },
            "in" | "в" => match place(&value) {
                Some(found) => { asked.place = Some(found); true }
                None => false,
            },
            "older_than" | "старше" => match period(&value) {
                Some(span) => { asked.until = Some(now - span); true }
                None => false,
            },
            "newer_than" | "новее" => match period(&value) {
                Some(span) => { asked.since = Some(now - span); true }
                None => false,
            },
            "before" | "older" | "до" => match day(&value) {
                Some(at) => { asked.until = Some(at); true }
                None => false,
            },
            "after" | "newer" | "после" => match day(&value) {
                Some(at) => { asked.since = Some(at); true }
                None => false,
            },
            "larger" | "size" | "больше" => match size(&value) {
                Some(bytes) => { asked.larger = Some(bytes); true }
                None => false,
            },
            "smaller" | "меньше" => match size(&value) {
                Some(bytes) => { asked.smaller = Some(bytes); true }
                None => false,
            },
            _ => false,
        };

        if !taken {
            words.push(piece);
        }
    }

    asked.words = words.join(" ");
    asked
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn words_without_operators_stay_words() {
        let asked = parse("invoice from hosting", NOW);
        assert_eq!(asked.words, "invoice from hosting");
        assert!(!asked.has_operators());
    }

    #[test]
    fn gmail_operators_are_parsed() {
        let asked = parse("from:olga has:attachment is:unread in:sent invoice older_than:7d larger:5M", NOW);
        assert_eq!(asked.from, "olga");
        assert!(asked.has_attachment);
        assert_eq!(asked.read, Some(false));
        assert_eq!(asked.place, Some(Place::Sent));
        assert_eq!(asked.until, Some(NOW - 7 * 86_400));
        assert_eq!(asked.larger, Some(5 * 1024 * 1024));
        assert_eq!(asked.words, "invoice");
        assert!(asked.has_operators());
    }

    #[test]
    fn russian_operators_mean_the_same() {
        let asked = parse("от:ольга кому:derek тема:отчёт в:архив метка:Клиенты файл:pdf новее:2н есть:вложение", NOW);
        assert_eq!((asked.from.as_str(), asked.to.as_str(), asked.subject.as_str()), ("ольга", "derek", "отчёт"));
        assert_eq!(asked.place, Some(Place::Archive));
        assert_eq!(asked.label, "Клиенты");
        assert_eq!(asked.filename, "pdf");
        assert_eq!(asked.since, Some(NOW - 14 * 86_400));
        assert!(asked.has_attachment);
        assert_eq!(asked.words, "");
    }

    #[test]
    fn quotes_hold_a_value_with_spaces() {
        let asked = parse("from:\"Olga Smith\" \"exact phrase\" word", NOW);
        assert_eq!(asked.from, "Olga Smith");
        assert_eq!(asked.words, "\"exact phrase\" word");
        // Guillemets are the same quotes.
        assert_eq!(parse("from:«Olga Smith»", NOW).from, "Olga Smith");
    }

    #[test]
    fn a_minus_excludes_a_word_but_not_a_hyphen_inside() {
        let asked = parse("invoice -ads e-mail -\"two words\"", NOW);
        assert_eq!(asked.exclude, vec!["ads".to_string(), "two words".to_string()]);
        assert_eq!(asked.words, "invoice e-mail");
    }

    #[test]
    fn unknown_and_unparsed_stays_words() {
        // A time, "Re:" and an address are not operators.
        let asked = parse("meeting 10:30 Re: http://example.com older_than:yesterday is:strange", NOW);
        assert!(!asked.has_operators());
        assert_eq!(asked.words, "meeting 10:30 Re: http://example.com older_than:yesterday is:strange");
    }

    #[test]
    fn dates_sizes_and_periods() {
        assert_eq!(period("7d"), Some(7 * 86_400));
        assert_eq!(period("2w"), Some(14 * 86_400));
        assert_eq!(period("3м"), Some(90 * 86_400));
        assert_eq!(period("1y"), Some(365 * 86_400));
        assert_eq!(period("5"), Some(5 * 86_400));
        assert_eq!(period("0d"), None);
        assert_eq!(period("d"), None);

        assert_eq!(size("500"), Some(500));
        assert_eq!(size("200K"), Some(200 * 1024));
        assert_eq!(size("5mb"), Some(5 * 1024 * 1024));
        assert_eq!(size("2М"), Some(2 * 1024 * 1024));
        assert_eq!(size("lots"), None);

        // One and the same day in three notations.
        let a = day("2026/10/01");
        assert!(a.is_some());
        assert_eq!(a, day("2026-10-01"));
        assert_eq!(a, day("01.10.2026"));
        assert_eq!(day("31.02.2026"), None);

        let asked = parse("after:2026/10/01 before:2026/10/08", NOW);
        assert_eq!(asked.until.unwrap() - asked.since.unwrap(), 7 * 86_400);
    }

    #[test]
    fn places_and_states() {
        assert_eq!(parse("in:trash", NOW).place, Some(Place::Trash));
        assert_eq!(parse("in:spam", NOW).place, Some(Place::Junk));
        assert_eq!(parse("in:anywhere", NOW).place, Some(Place::Anywhere));
        assert_eq!(parse("в:корзина", NOW).place, Some(Place::Trash));
        assert_eq!(parse("is:read", NOW).read, Some(true));
        assert!(parse("is:starred", NOW).flagged);
        assert!(parse("is:muted", NOW).muted);
        // An unknown place is just words.
        assert_eq!(parse("in:nowhere", NOW).words, "in:nowhere");
    }
}
