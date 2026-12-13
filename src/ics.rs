// SPDX-License-Identifier: AGPL-3.0-only
//! Calendar invitations.
//!
//! A meeting is sent as a `text/calendar` attachment, and without parsing this file
//! the invitation looks like an email with an obscure `invite.ics`: to learn
//! when the meeting is, one has to open the attachment in another program.
//!
//! The parsing here is our own and deliberately narrow. Full iCalendar support means
//! recurring events, time zones, a separate database and half of a
//! calendar application. We need to answer three questions (what, when and
//! who invites) and to let people answer "yes / no".

use chrono::{DateTime, TimeZone, Utc};

use crate::when::Local;

/// A parsed invitation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Invite {
    pub summary: String,
    pub description: String,
    pub location: String,
    pub organizer: String,
    /// Start and end in unix seconds.
    pub starts_at: Option<i64>,
    pub ends_at: Option<i64>,
    /// `REQUEST` invites, `CANCEL` cancels, `REPLY` answers us.
    pub method: String,
    pub uid: String,
    /// The `SEQUENCE` line: needed in the reply, otherwise it is considered stale.
    pub sequence: i64,
    /// The recurrence rule as is: "every Tuesday" and the like.
    pub rrule: String,
}

impl Invite {
    /// The meeting was cancelled.
    pub fn cancelled(&self) -> bool {
        self.method.eq_ignore_ascii_case("CANCEL")
    }

    /// A human time line: "12 August, 14:00 – 15:30".
    pub fn when(&self, months: &[String]) -> String {
        let Some(start) = self.starts_at.and_then(local) else {
            return String::new();
        };

        let month = months
            .get(chrono::Datelike::month0(&start) as usize)
            .cloned()
            .unwrap_or_default();

        let head = format!("{} {}, {}", start.format("%-d"), month, start.format("%H:%M"));

        match self.ends_at.and_then(local) {
            Some(end) if end.date_naive() == start.date_naive() => {
                format!("{head} — {}", end.format("%H:%M"))
            }
            Some(end) => format!("{head} — {}", end.format("%d.%m.%Y %H:%M")),
            None => head,
        }
    }
}

fn local(ts: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(ts, 0).single()
}

/// Parses the content of an `.ics`.
///
/// Returns the first event: there is almost always one invitation, and if there are
/// several, the one the email came for must be shown.
pub fn parse(raw: &[u8]) -> Option<Invite> {
    let text = String::from_utf8_lossy(raw);
    let lines = unfold(&text);

    let mut invite = Invite::default();
    let mut inside_event = false;

    for line in &lines {
        let (name, params, value) = split_line(line);
        let upper = name.to_ascii_uppercase();

        match upper.as_str() {
            "BEGIN" if value.eq_ignore_ascii_case("VEVENT") => inside_event = true,
            "END" if value.eq_ignore_ascii_case("VEVENT") => break,
            "METHOD" if !inside_event => invite.method = value.to_string(),
            _ if !inside_event => {}

            "SUMMARY" => invite.summary = unescape(value),
            "DESCRIPTION" => invite.description = unescape(value),
            "LOCATION" => invite.location = unescape(value),
            "UID" => invite.uid = value.to_string(),
            "SEQUENCE" => invite.sequence = value.trim().parse().unwrap_or(0),
            "ORGANIZER" => invite.organizer = address_of(value),
            "DTSTART" => invite.starts_at = parse_time(value, params),
            "DTEND" => invite.ends_at = parse_time(value, params),
            "RRULE" => invite.rrule = value.trim().to_string(),
            _ => {}
        }
    }

    if invite.summary.is_empty() && invite.starts_at.is_none() {
        return None;
    }
    if invite.method.is_empty() {
        invite.method = "REQUEST".into();
    }

    Some(invite)
}

/// Joins line continuations.
///
/// In iCalendar a long line is cut, and the continuation starts with
/// a space or a tab. Without joining, a long meeting description turns
/// into a set of stubs.
fn unfold(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    for raw in text.split('\n') {
        let line = raw.trim_end_matches('\r');
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = out.last_mut() {
                last.push_str(&line[1..]);
                continue;
            }
        }
        out.push(line.to_string());
    }

    out
}

/// Splits a line into the name, parameters and value: `DTSTART;TZID=Europe/Moscow:20260812T140000`.
fn split_line(line: &str) -> (&str, &str, &str) {
    let Some(colon) = line.find(':') else {
        return (line, "", "");
    };
    let (head, value) = line.split_at(colon);
    let value = &value[1..];

    match head.find(';') {
        Some(semi) => (&head[..semi], &head[semi + 1..], value),
        None => (head, "", value),
    }
}

/// The event time.
///
/// Three kinds. With the `Z` mark, UTC. With `TZID`, local time of the given zone:
/// a colleague from Vladivostok sends "14:00" their way, and without conversion
/// the meeting slides by seven hours. With neither, the local time of whoever
/// sent it; nothing better than one's own zone can be thought up here.
fn parse_time(value: &str, params: &str) -> Option<i64> {
    let value = value.trim();

    // An all-day event: `VALUE=DATE:20260812`.
    if params.to_ascii_uppercase().contains("VALUE=DATE") || value.len() == 8 {
        let date = chrono::NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
        let start = date.and_hms_opt(0, 0, 0)?;
        return Local
            .from_local_datetime(&start)
            .single()
            .map(|dt| dt.timestamp());
    }

    if let Some(stripped) = value.strip_suffix('Z') {
        let naive = chrono::NaiveDateTime::parse_from_str(stripped, "%Y%m%dT%H%M%S").ok()?;
        return Some(Utc.from_utc_datetime(&naive).timestamp());
    }

    let naive = chrono::NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S").ok()?;

    // The zone from `TZID`. An unknown name is no reason to give up the meeting:
    // we count in our own zone, as before.
    if let Some(zone) = timezone_of(params) {
        if let Some(dt) = zone.from_local_datetime(&naive).single() {
            return Some(dt.timestamp());
        }
    }

    Local
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.timestamp())
}

/// Gets the zone out of the line parameters.
///
/// Windows names like `Russian Standard Time` occur no less often than
/// standard ones: Outlook sends them. We translate the most common ones; the rest fall
/// to our own zone, which is more honest than a made-up offset.
fn timezone_of(params: &str) -> Option<chrono_tz::Tz> {
    let raw = params
        .split(';')
        .find_map(|part| {
            let (name, value) = part.split_once('=')?;
            name.trim().eq_ignore_ascii_case("TZID").then(|| value.trim())
        })?
        .trim_matches('"');

    if let Ok(zone) = raw.parse::<chrono_tz::Tz>() {
        return Some(zone);
    }

    let windows = match raw.to_ascii_lowercase().as_str() {
        "russian standard time" => "Europe/Moscow",
        "kaliningrad standard time" => "Europe/Kaliningrad",
        "ekaterinburg standard time" => "Asia/Yekaterinburg",
        "north asia east standard time" => "Asia/Irkutsk",
        "vladivostok standard time" => "Asia/Vladivostok",
        "w. europe standard time" => "Europe/Berlin",
        "central europe standard time" => "Europe/Budapest",
        "central european standard time" => "Europe/Warsaw",
        "romance standard time" => "Europe/Paris",
        "gmt standard time" => "Europe/London",
        "eastern standard time" => "America/New_York",
        "central standard time" => "America/Chicago",
        "mountain standard time" => "America/Denver",
        "pacific standard time" => "America/Los_Angeles",
        "korea standard time" => "Asia/Seoul",
        "china standard time" => "Asia/Shanghai",
        "tokyo standard time" => "Asia/Tokyo",
        "utc" => "UTC",
        _ => return None,
    };

    windows.parse().ok()
}

/// The address from a value like `mailto:jane@example.com`.
fn address_of(value: &str) -> String {
    value
        .trim()
        .strip_prefix("mailto:")
        .or_else(|| value.trim().strip_prefix("MAILTO:"))
        .unwrap_or(value.trim())
        .to_string()
}

/// Unescapes: `\,` `\;` `\n`.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();

    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') | Some('N') => out.push('\n'),
            Some(other) => out.push(other),
            None => break,
        }
    }

    out
}

/// Builds a reply to an invitation.
///
/// A reply is the same `.ics`, only with `METHOD:REPLY` and one attendee:
/// us, with the decision filled in. The calendar on the other side parses it
/// itself and moves the status in its meeting.
pub fn reply(invite: &Invite, me: &str, decision: Decision) -> String {
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let start = invite
        .starts_at
        .and_then(|ts| Utc.timestamp_opt(ts, 0).single())
        .map(|dt| dt.format("%Y%m%dT%H%M%SZ").to_string())
        .unwrap_or_else(|| stamp.clone());

    format!(
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         PRODID:-//mailrust//RU\r\n\
         METHOD:REPLY\r\n\
         BEGIN:VEVENT\r\n\
         UID:{uid}\r\n\
         SEQUENCE:{sequence}\r\n\
         DTSTAMP:{stamp}\r\n\
         DTSTART:{start}\r\n\
         ORGANIZER:mailto:{organizer}\r\n\
         ATTENDEE;PARTSTAT={status}:mailto:{me}\r\n\
         SUMMARY:{summary}\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n",
        uid = invite.uid,
        sequence = invite.sequence,
        stamp = stamp,
        start = start,
        organizer = invite.organizer,
        status = decision.partstat(),
        me = me,
        summary = escape(&invite.summary),
    )
}

/// What the person decided about the meeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Yes,
    Maybe,
    No,
}

impl Decision {
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "yes" => Self::Yes,
            "maybe" => Self::Maybe,
            "no" => Self::No,
            _ => return None,
        })
    }

    fn partstat(self) -> &'static str {
        match self {
            Self::Yes => "ACCEPTED",
            Self::Maybe => "TENTATIVE",
            Self::No => "DECLINED",
        }
    }

    /// The string key for the reply email's subject.
    pub fn key(self) -> &'static str {
        match self {
            Self::Yes => "ics_reply_yes",
            Self::Maybe => "ics_reply_maybe",
            Self::No => "ics_reply_no",
        }
    }

    /// A short name of the decision: what is stored in the database and goes into a class
    /// on the page. A dictionary key does not fit for this: it is about translation,
    /// not about the decision itself.
    pub fn short(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::Maybe => "maybe",
            Self::No => "no",
        }
    }
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace('\n', "\\n")
}

// ── Subscription ────────────────────────────────────────────────────────

/// A meeting in the calendar subscription.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FeedEvent {
    pub uid: String,
    pub summary: String,
    pub location: String,
    pub organizer: String,
    pub starts_at: i64,
    pub ends_at: Option<i64>,
    pub cancelled: bool,
    /// The person answered "maybe".
    pub tentative: bool,
    pub rrule: String,
    pub sequence: i64,
}

/// A calendar line is no longer than 75 bytes: a long one is wrapped with a space at
/// the start of the continuation: the format requires it, and strict calendars without it
/// cut a long subject off. We cut at a character boundary, not in the middle of one.
fn fold(line: &str, out: &mut String) {
    let mut width = 0;
    for ch in line.chars() {
        let size = ch.len_utf8();
        if width + size > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(ch);
        width += size;
    }
    out.push_str("\r\n");
}

/// A value that goes into the line as is (a meeting id, an address):
/// without line breaks and other control characters: otherwise someone else's
/// invitation would add its own lines to our calendar.
fn plain(value: &str) -> String {
    value.chars().filter(|ch| !ch.is_control()).collect::<String>().trim().to_string()
}

/// Words (subject, place): a line break stays a line break (the format
/// can write it); other control characters are thrown out.
fn words(value: &str) -> String {
    let clean: String = value.replace("\r\n", "\n").chars().filter(|ch| *ch == '\n' || !ch.is_control()).collect();
    escape(clean.trim())
}

/// A recurrence rule fits the calendar only if it is a single rule:
/// letters, digits and the signs such rules consist of.
fn sane_rule(rule: &str) -> bool {
    let rule = rule.trim();
    rule.to_ascii_uppercase().starts_with("FREQ=") && rule.len() <= 300 && rule.chars().all(|ch| ch.is_ascii_alphanumeric() || "=;,:+-".contains(ch))
}

/// Builds the calendar for a subscription: a phone or computer calendar fetches it
/// and shows the person's meetings itself.
///
/// Time is in UTC with the `Z` mark. An all-day meeting (it starts at local
/// midnight and ends at local midnight or not at all) goes
/// as a date, without hours: otherwise in another zone it would slide to the neighbouring day.
pub fn feed(name: &str, events: &[FeedEvent]) -> String {
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let moment = |ts: i64| Utc.timestamp_opt(ts, 0).single().map(|dt| dt.format("%Y%m%dT%H%M%SZ").to_string());
    let midnight = |ts: i64| local(ts).filter(|dt| chrono::Timelike::num_seconds_from_midnight(dt) == 0);

    let mut out = String::new();
    for line in ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//mailrust//RU", "CALSCALE:GREGORIAN", "METHOD:PUBLISH"] {
        fold(line, &mut out);
    }
    fold(&format!("X-WR-CALNAME:{}", words(&plain(name))), &mut out);
    // How often to check: more often is pointless, less often and a meeting comes late.
    fold("REFRESH-INTERVAL;VALUE=DURATION:PT1H", &mut out);
    fold("X-PUBLISHED-TTL:PT1H", &mut out);

    for event in events {
        let uid = plain(&event.uid);
        let Some(start) = moment(event.starts_at) else {
            continue;
        };
        if uid.is_empty() {
            continue;
        }
        fold("BEGIN:VEVENT", &mut out);
        fold(&format!("UID:{uid}"), &mut out);
        fold(&format!("DTSTAMP:{stamp}"), &mut out);
        fold(&format!("SEQUENCE:{}", event.sequence.max(0)), &mut out);

        let whole_day = midnight(event.starts_at).filter(|_| event.ends_at.is_none_or(|end| end > event.starts_at && midnight(end).is_some()));
        match whole_day {
            Some(day) => {
                let end = event.ends_at.and_then(midnight).map(|end| end.date_naive()).unwrap_or(day.date_naive() + chrono::Duration::days(1));
                fold(&format!("DTSTART;VALUE=DATE:{}", day.format("%Y%m%d")), &mut out);
                fold(&format!("DTEND;VALUE=DATE:{}", end.format("%Y%m%d")), &mut out);
            }
            None => {
                fold(&format!("DTSTART:{start}"), &mut out);
                // The end is unknown: we do not make one up: the meeting stands as a mark
                // at its hour.
                if let Some(end) = event.ends_at.filter(|end| *end > event.starts_at).and_then(moment) {
                    fold(&format!("DTEND:{end}"), &mut out);
                }
            }
        }

        fold(&format!("SUMMARY:{}", words(&event.summary)), &mut out);
        if !event.location.trim().is_empty() {
            fold(&format!("LOCATION:{}", words(&event.location)), &mut out);
        }
        let organizer = plain(&event.organizer);
        if organizer.contains('@') && !organizer.contains([' ', ':', ';', ',']) {
            fold(&format!("ORGANIZER:mailto:{organizer}"), &mut out);
        }
        if sane_rule(&event.rrule) {
            fold(&format!("RRULE:{}", event.rrule.trim()), &mut out);
        }
        let status = if event.cancelled {
            "CANCELLED"
        } else if event.tentative {
            "TENTATIVE"
        } else {
            "CONFIRMED"
        };
        fold(&format!("STATUS:{status}"), &mut out);
        fold("END:VEVENT", &mut out);
    }
    fold("END:VCALENDAR", &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\n\
UID:abc-123\r\nSEQUENCE:2\r\nSUMMARY:Flight debri\r\n ef\r\nLOCATION:Meeting room\r\n\
ORGANIZER:mailto:boss@fornax.org\r\nDTSTART:20260812T140000Z\r\nDTEND:20260812T153000Z\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn a_built_invitation_reads_back() {
        let meeting = NewMeeting {
            summary: "Catalogue stand-up".into(),
            location: "Meeting room on the second floor".into(),
            description: "Discuss stock".into(),
            starts_at: 1_786_500_000,
            ends_at: 1_786_503_600,
            organizer: "derek@fornax.org".into(),
            attendees: vec!["olga@fornax.org".into(), "max@fornax.org".into()],
        };

        let text = invitation(&meeting, "test-uid@fornax.org");

        // Our own invitation must parse with our own parser:
        // otherwise it will not parse on the other side either.
        let back = parse(text.as_bytes()).unwrap();
        assert_eq!(back.summary, "Catalogue stand-up");
        assert_eq!(back.location, "Meeting room on the second floor");
        assert_eq!(back.uid, "test-uid@fornax.org");
        assert_eq!(back.starts_at, Some(1_786_500_000));
        assert_eq!(back.method, "REQUEST");

        // Without answers from attendees the invitation shows as an announcement.
        assert_eq!(text.matches("RSVP=TRUE").count(), 2);
    }

    #[test]
    fn parses_an_invitation() {
        let invite = parse(SAMPLE.as_bytes()).expect("invitation parsed");
        // The line continuation must be joined, not left as a stub.
        assert_eq!(invite.summary, "Flight debrief");
        assert_eq!(invite.location, "Meeting room");
        assert_eq!(invite.organizer, "boss@fornax.org");
        assert_eq!(invite.method, "REQUEST");
        assert_eq!(invite.sequence, 2);
        assert!(invite.starts_at.is_some());
        assert!(invite.ends_at > invite.starts_at);
    }

    #[test]
    fn the_reply_carries_the_decision_and_the_same_uid() {
        let invite = parse(SAMPLE.as_bytes()).unwrap();
        let body = reply(&invite, "derek@fornax.org", Decision::Yes);
        assert!(body.contains("METHOD:REPLY"));
        assert!(body.contains("UID:abc-123"));
        assert!(body.contains("PARTSTAT=ACCEPTED:mailto:derek@fornax.org"));
    }

    #[test]
    fn the_subscription_builds_meetings_into_a_calendar_that_reads_back() {
        let events = vec![
            FeedEvent {
                uid: "sync-1@fornax.org".into(),
                summary: "Stand-up; catalogue, stock".into(),
                location: "Meeting room\nsecond floor".into(),
                organizer: "boss@fornax.org".into(),
                starts_at: 1_786_500_000,
                ends_at: Some(1_786_503_600),
                rrule: "FREQ=WEEKLY;BYDAY=TU".into(),
                sequence: 2,
                ..Default::default()
            },
            FeedEvent { uid: "maybe-2".into(), summary: "Call".into(), starts_at: 1_786_600_000, tentative: true, ..Default::default() },
            FeedEvent { uid: "off-3".into(), summary: "Cancelled".into(), starts_at: 1_786_700_000, ends_at: Some(1_786_700_000), cancelled: true, ..Default::default() },
            // Without a meeting id there is nothing to put into the calendar.
            FeedEvent { uid: " ".into(), summary: "No id".into(), starts_at: 1_786_800_000, ..Default::default() },
        ];
        let text = feed("mailrust — derek", &events);

        assert!(text.starts_with("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n") && text.ends_with("END:VCALENDAR\r\n"));
        assert!(text.contains("METHOD:PUBLISH\r\n") && text.contains("X-WR-CALNAME:mailrust — derek\r\n"));
        assert_eq!((text.matches("BEGIN:VEVENT").count(), text.matches("END:VEVENT").count()), (3, 3));
        // Characters that have their own meaning in the format are escaped.
        assert!(text.contains("SUMMARY:Stand-up\\; catalogue\\, stock\r\n") && text.contains("LOCATION:Meeting room\\nsecond floor\r\n"));
        assert!(text.contains("DTSTART:20260812T") && text.contains("RRULE:FREQ=WEEKLY;BYDAY=TU\r\n") && text.contains("SEQUENCE:2\r\n"));
        assert!(text.contains("ORGANIZER:mailto:boss@fornax.org\r\n"));
        assert_eq!((text.matches("STATUS:CONFIRMED").count(), text.matches("STATUS:TENTATIVE").count(), text.matches("STATUS:CANCELLED").count()), (1, 1, 1));
        // The end is unknown or not after the start: we do not make one up.
        assert_eq!(text.matches("DTEND").count(), 1);
        // Every line ends properly, there are no lone line breaks.
        assert!(!text.replace("\r\n", "").contains(['\r', '\n']));

        // Our own parser reads it back: the first meeting is the same one.
        let back = parse(text.as_bytes()).unwrap();
        assert_eq!((back.uid.as_str(), back.summary.as_str(), back.starts_at, back.ends_at), ("sync-1@fornax.org", "Stand-up; catalogue, stock", Some(1_786_500_000), Some(1_786_503_600)));
        assert_eq!((back.rrule.as_str(), back.sequence, back.organizer.as_str()), ("FREQ=WEEKLY;BYDAY=TU", 2, "boss@fornax.org"));
    }

    #[test]
    fn a_foreign_invitation_does_not_add_its_own_lines_to_the_subscription() {
        let nasty = FeedEvent {
            uid: "x\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:planted".into(),
            summary: "Subject\r\nATTENDEE:mailto:evil@example.com".into(),
            organizer: "boss@fornax.org\r\nX-EVIL:1".into(),
            rrule: "FREQ=DAILY\r\nX-EVIL:2".into(),
            starts_at: 1_786_500_000,
            ..Default::default()
        };
        let text = feed("calendar\r\nX-EVIL:0", &[nasty, FeedEvent { uid: "ok".into(), organizer: "Ivan Petrov".into(), rrule: "every Tuesday".into(), starts_at: 1_786_500_000, ..Default::default() }]);
        // Not a single line break except our own: every line ends properly.
        assert!(!text.replace("\r\n", "").contains(['\r', '\n']), "{text:?}");
        // There are no lines with planted names: everything foreign stayed inside its own values.
        for planted in ["\r\nUID:planted", "\r\nATTENDEE", "\r\nX-EVIL", "\r\nRRULE"] {
            assert!(!text.contains(planted), "{planted}: {text}");
        }
        assert_eq!((text.matches("\r\nBEGIN:VEVENT\r\n").count(), text.matches("\r\nEND:VEVENT\r\n").count()), (2, 2));
        // An organizer without an address does not go into an address line.
        assert_eq!(text.matches("ORGANIZER").count(), 0);
    }

    #[test]
    fn a_long_line_is_wrapped_at_a_character_boundary() {
        let mut out = String::new();
        fold(&format!("SUMMARY:{}", "ü".repeat(100)), &mut out);
        let lines: Vec<&str> = out.trim_end_matches("\r\n").split("\r\n").collect();
        assert!(lines.len() >= 3 && lines.iter().all(|line| line.len() <= 75), "{lines:?}");
        assert!(lines[1..].iter().all(|line| line.starts_with(' ')));
        // Joined back, it is the same.
        assert_eq!(lines.iter().enumerate().map(|(n, line)| if n == 0 { *line } else { &line[1..] }).collect::<String>(), format!("SUMMARY:{}", "ü".repeat(100)));
        assert_eq!(unfold(&out).first().map(String::as_str), Some(format!("SUMMARY:{}", "ü".repeat(100)).as_str()));
        let mut short = String::new();
        fold("END:VEVENT", &mut short);
        assert_eq!(short, "END:VEVENT\r\n");
    }

    #[test]
    fn an_all_day_meeting_goes_into_the_subscription_as_a_date() {
        // Local midnight, whatever the zone of whoever builds it.
        let day = |y, m, d| Local.with_ymd_and_hms(y, m, d, 0, 0, 0).single().unwrap().timestamp();
        let text = feed("k", &[
            FeedEvent { uid: "one".into(), starts_at: day(2026, 10, 12), ends_at: Some(day(2026, 10, 13)), ..Default::default() },
            FeedEvent { uid: "trip".into(), starts_at: day(2026, 10, 14), ends_at: Some(day(2026, 10, 17)), ..Default::default() },
            FeedEvent { uid: "open".into(), starts_at: day(2026, 10, 20), ..Default::default() },
            FeedEvent { uid: "timed".into(), starts_at: day(2026, 10, 21) + 3600, ends_at: Some(day(2026, 10, 22)), ..Default::default() },
        ]);
        assert!(text.contains("DTSTART;VALUE=DATE:20261012\r\nDTEND;VALUE=DATE:20261013\r\n"), "{text}");
        assert!(text.contains("DTSTART;VALUE=DATE:20261014\r\nDTEND;VALUE=DATE:20261017\r\n"));
        assert!(text.contains("DTSTART;VALUE=DATE:20261020\r\nDTEND;VALUE=DATE:20261021\r\n"));
        assert_eq!(text.matches("VALUE=DATE").count(), 6, "a meeting with a start hour is not all-day");
    }

    #[test]
    fn an_email_without_a_calendar_is_not_an_invitation() {
        assert_eq!(parse(b"BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n"), None);
    }
}

/// What is needed to invite people to a meeting.
#[derive(Debug, Clone, Default)]
pub struct NewMeeting {
    pub summary: String,
    pub location: String,
    pub description: String,
    /// Start and end in unix seconds.
    pub starts_at: i64,
    pub ends_at: i64,
    /// Who invites and who is invited.
    pub organizer: String,
    pub attendees: Vec<String>,
}

/// Builds a cancellation of one's own meeting.
///
/// The same `UID` as in the invitation and a revision number bigger than before:
/// by them the attendee's calendar finds the meeting and removes it. Without the bigger
/// number the cancellation would be taken for a late copy of an old email.
pub fn cancellation(meeting: &NewMeeting, uid: &str, sequence: i64) -> String {
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();

    let moment = |ts: i64| {
        Utc.timestamp_opt(ts, 0)
            .single()
            .map(|dt| dt.format("%Y%m%dT%H%M%SZ").to_string())
            .unwrap_or_else(|| stamp.clone())
    };

    let mut out = format!(
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         PRODID:-//mailrust//RU\r\n\
         METHOD:CANCEL\r\n\
         BEGIN:VEVENT\r\n\
         UID:{uid}\r\n\
         SEQUENCE:{sequence}\r\n\
         STATUS:CANCELLED\r\n\
         DTSTAMP:{stamp}\r\n\
         DTSTART:{start}\r\n\
         DTEND:{end}\r\n\
         SUMMARY:{summary}\r\n\
         ORGANIZER:mailto:{organizer}\r\n",
        start = moment(meeting.starts_at),
        end = moment(meeting.ends_at),
        summary = escape(&meeting.summary),
        organizer = meeting.organizer,
    );

    for who in &meeting.attendees {
        out.push_str(&format!("ATTENDEE:mailto:{}\r\n", who.trim()));
    }

    out.push_str("END:VEVENT\r\nEND:VCALENDAR\r\n");
    out
}

/// Builds an invitation.
///
/// Time is written in UTC with the `Z` mark: that way it is understood the same in Moscow and
/// in Vladivostok. Local time without a zone is the most common reason
/// a meeting stands at the wrong hour for the recipient.
pub fn invitation(meeting: &NewMeeting, uid: &str) -> String {
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();

    let moment = |ts: i64| {
        Utc.timestamp_opt(ts, 0)
            .single()
            .map(|dt| dt.format("%Y%m%dT%H%M%SZ").to_string())
            .unwrap_or_else(|| stamp.clone())
    };

    let mut out = format!(
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         PRODID:-//mailrust//RU\r\n\
         METHOD:REQUEST\r\n\
         BEGIN:VEVENT\r\n\
         UID:{uid}\r\n\
         SEQUENCE:0\r\n\
         DTSTAMP:{stamp}\r\n\
         DTSTART:{start}\r\n\
         DTEND:{end}\r\n\
         SUMMARY:{summary}\r\n\
         ORGANIZER:mailto:{organizer}\r\n",
        uid = uid,
        stamp = stamp,
        start = moment(meeting.starts_at),
        end = moment(meeting.ends_at),
        summary = escape(&meeting.summary),
        organizer = meeting.organizer,
    );

    if !meeting.location.trim().is_empty() {
        out.push_str(&format!("LOCATION:{}\r\n", escape(&meeting.location)));
    }
    if !meeting.description.trim().is_empty() {
        out.push_str(&format!("DESCRIPTION:{}\r\n", escape(&meeting.description)));
    }

    for who in &meeting.attendees {
        // We expect an answer from everyone: without `RSVP=TRUE` mail programs
        // show the invitation as an announcement, without answer buttons.
        out.push_str(&format!(
            "ATTENDEE;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:{}\r\n",
            who.trim()
        ));
    }

    out.push_str("END:VEVENT\r\nEND:VCALENDAR\r\n");
    out
}
