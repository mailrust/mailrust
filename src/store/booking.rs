// SPDX-License-Identifier: AGPL-3.0-only
//! Meeting booking: booking pages and the bookings themselves.

use anyhow::Result;
use chrono_tz::Tz;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::Store;
use crate::booking::{Hours, MAX_HORIZON, MINUTES};

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// How many booking pages a person has: "intro", "demo",
/// "consultation" come in ones, not hundreds.
pub const PAGES_MAX: i64 = 20;

/// How many bookings one page accepts per hour. The form is open to everyone, and
/// without a limit it could flood the calendar and other people's mailboxes with invitations.
pub const HOURLY_MAX: i64 = 30;

/// A booking page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub id: i64,
    pub user_id: i64,
    pub slug: String,
    pub title: String,
    pub note: String,
    pub minutes: i64,
    pub account_id: Option<i64>,
    pub location: String,
    pub timezone: String,
    pub days: Vec<u32>,
    pub from_hour: i64,
    pub to_hour: i64,
    pub gap_minutes: i64,
    pub notice_hours: i64,
    pub horizon_days: i64,
    pub lang: String,
    pub active: bool,
    pub created_at: i64,
}

impl Page {
    /// Office hours, for counting the slots.
    pub fn hours(&self) -> Hours {
        Hours {
            days: self.days.clone(),
            from_hour: self.from_hour.clamp(0, 24) as u32,
            to_hour: self.to_hour.clamp(0, 24) as u32,
            minutes: self.minutes,
            gap_minutes: self.gap_minutes,
            notice_hours: self.notice_hours,
            horizon_days: self.horizon_days,
        }
    }

    /// The owner's zone; not named or not parsed means universal time.
    pub fn zone(&self) -> Tz {
        crate::when::parse_zone(&self.timezone).unwrap_or(chrono_tz::UTC)
    }
}

/// What the person sets on a page with the form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageEdit {
    pub title: String,
    pub note: String,
    /// The name in the address; empty means we make one up.
    pub slug: String,
    pub minutes: i64,
    pub account_id: i64,
    pub location: String,
    pub timezone: String,
    pub days: Vec<u32>,
    pub from_hour: i64,
    pub to_hour: i64,
    pub gap_minutes: i64,
    pub notice_hours: i64,
    pub horizon_days: i64,
    pub active: bool,
}

/// A meeting booking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Booking {
    pub id: i64,
    pub page_id: Option<i64>,
    pub user_id: i64,
    pub event_uid: String,
    pub name: String,
    pub email: String,
    pub note: String,
    pub starts_at: i64,
    pub ends_at: i64,
    pub prospect_id: Option<i64>,
    pub cancelled_at: Option<i64>,
    pub created_at: i64,
    /// What the page that was used for booking was called; empty means it is gone.
    pub page_title: String,
}

/// A new booking, for saving.
#[derive(Debug, Clone)]
pub struct NewBooking {
    pub name: String,
    pub email: String,
    pub note: String,
    pub starts_at: i64,
    pub ends_at: i64,
    pub prospect_id: Option<i64>,
    pub event_uid: String,
    /// The secret of the "cancel" link: its fingerprint goes into the database.
    pub cancel_token: String,
}

const PAGE: &str = "id, user_id, slug, title, note, minutes, account_id, location, timezone, days, from_hour, to_hour,
    gap_minutes, notice_hours, horizon_days, lang, active, created_at";

fn read_page(row: &rusqlite::Row) -> rusqlite::Result<Page> {
    Ok(Page {
        id: row.get(0)?,
        user_id: row.get(1)?,
        slug: row.get(2)?,
        title: row.get(3)?,
        note: row.get(4)?,
        minutes: row.get(5)?,
        account_id: row.get(6)?,
        location: row.get(7)?,
        timezone: row.get(8)?,
        days: crate::booking::parse_days(&row.get::<_, String>(9)?),
        from_hour: row.get(10)?,
        to_hour: row.get(11)?,
        gap_minutes: row.get(12)?,
        notice_hours: row.get(13)?,
        horizon_days: row.get(14)?,
        lang: row.get(15)?,
        active: row.get::<_, i64>(16)? != 0,
        created_at: row.get(17)?,
    })
}

const BOOKING: &str = "b.id, b.page_id, b.user_id, b.event_uid, b.name, b.email, b.note, b.starts_at, b.ends_at, b.prospect_id,
    b.cancelled_at, b.created_at, coalesce((SELECT p.title FROM booking_pages p WHERE p.id = b.page_id), '')";

fn read_booking(row: &rusqlite::Row) -> rusqlite::Result<Booking> {
    Ok(Booking {
        id: row.get(0)?,
        page_id: row.get(1)?,
        user_id: row.get(2)?,
        event_uid: row.get(3)?,
        name: row.get(4)?,
        email: row.get(5)?,
        note: row.get(6)?,
        starts_at: row.get(7)?,
        ends_at: row.get(8)?,
        prospect_id: row.get(9)?,
        cancelled_at: row.get(10)?,
        created_at: row.get(11)?,
        page_title: row.get(12)?,
    })
}

/// The fingerprint of a cancel link secret.
fn fingerprint(token: &str) -> String {
    hex::encode(Sha256::digest(token.trim().as_bytes()))
}

/// A page name in the address: lowercase Latin letters, digits and hyphens, from three
/// to forty characters. `None` means it does not fit. "cancel" is taken: bookings are
/// cancelled by that word.
pub fn clean_slug(raw: &str) -> Option<String> {
    let slug: String = raw.trim().to_lowercase().chars().map(|c| if c == '_' || c == ' ' { '-' } else { c }).collect();
    let fits = (3..=40).contains(&slug.len())
        && slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && slug != "cancel";
    fits.then_some(slug)
}

impl Store {
    /// A person's booking pages, in the order they were created.
    pub fn booking_pages(&self, user_id: i64) -> Result<Vec<Page>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {PAGE} FROM booking_pages WHERE user_id = ?1 ORDER BY id"))?;
            let rows = stmt.query_map(params![user_id], read_page)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn booking_page(&self, user_id: i64, id: i64) -> Result<Option<Page>> {
        self.with_conn(|conn| {
            Ok(conn.query_row(&format!("SELECT {PAGE} FROM booking_pages WHERE user_id = ?1 AND id = ?2"), params![user_id, id], read_page).optional()?)
        })
    }

    /// A page by its name from the address, for a guest.
    pub fn booking_page_by_slug(&self, slug: &str) -> Result<Option<Page>> {
        self.with_conn(|conn| {
            Ok(conn.query_row(&format!("SELECT {PAGE} FROM booking_pages WHERE slug = ?1"), params![slug.trim().to_lowercase()], read_page).optional()?)
        })
    }

    /// Creates a page (`id` is zero) or edits one's own. Returns its id.
    ///
    /// Everything that came from the form is put in order here: the meeting length comes from
    /// its own list, hours stay within a day and in ascending order, the mailbox is
    /// only one the person may send from.
    pub fn save_booking_page(&self, user_id: i64, id: i64, edit: &PageEdit, lang: &str) -> Result<i64> {
        let title: String = edit.title.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
        anyhow::ensure!(!title.is_empty(), crate::i18n::told("told_meet_title"));
        let slug = match edit.slug.trim() {
            "" => None,
            raw => Some(clean_slug(raw).ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_meet_slug")))?),
        };
        let days = crate::booking::days_text(&edit.days);
        anyhow::ensure!(!days.is_empty(), crate::i18n::told("told_meet_days"));
        let from_hour = edit.from_hour.clamp(0, 23);
        let to_hour = edit.to_hour.clamp(1, 24);
        anyhow::ensure!(from_hour < to_hour, crate::i18n::told("told_meet_hours"));
        let minutes = MINUTES.iter().copied().find(|known| *known == edit.minutes).unwrap_or(30);
        anyhow::ensure!((to_hour - from_hour) * 60 >= minutes, crate::i18n::told("told_meet_hours"));
        anyhow::ensure!(self.may_write(user_id, edit.account_id)?, crate::i18n::told("told_no_rights"));
        let timezone = Some(edit.timezone.trim()).filter(|name| crate::when::parse_zone(name).is_some()).unwrap_or_default();
        let note: String = edit.note.trim().chars().take(1000).collect();
        let location: String = edit.location.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();

        self.with_conn(|conn| {
            let taken = |slug: &str| -> rusqlite::Result<bool> {
                conn.query_row("SELECT EXISTS (SELECT 1 FROM booking_pages WHERE slug = ?1 AND id != ?2)", params![slug, id], |row| row.get(0))
            };
            if id == 0 {
                let count: i64 = conn.query_row("SELECT count(*) FROM booking_pages WHERE user_id = ?1", params![user_id], |row| row.get(0))?;
                anyhow::ensure!(count < PAGES_MAX, crate::i18n::told("told_meet_many"));
            }
            // One's own name if it is free; without it, a random one until a free one is found.
            let slug = match slug {
                Some(slug) => {
                    anyhow::ensure!(!taken(&slug)?, crate::i18n::told("told_meet_slug_taken"));
                    Some(slug)
                }
                None if id == 0 => loop {
                    let made = crate::store::outreach::new_token()?.chars().take(10).collect::<String>();
                    if !taken(&made)? {
                        break Some(made);
                    }
                },
                // An edit without a name keeps the previous one.
                None => None,
            };

            if id == 0 {
                conn.execute(
                    "INSERT INTO booking_pages (user_id, slug, title, note, minutes, account_id, location, timezone, days, from_hour, to_hour,
                                                gap_minutes, notice_hours, horizon_days, lang, active, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                    params![
                        user_id,
                        slug.unwrap_or_default(),
                        title,
                        note,
                        minutes,
                        edit.account_id,
                        location,
                        timezone,
                        days,
                        from_hour,
                        to_hour,
                        edit.gap_minutes.clamp(0, 120),
                        edit.notice_hours.clamp(0, 720),
                        edit.horizon_days.clamp(1, MAX_HORIZON),
                        lang,
                        edit.active as i64,
                        now()
                    ],
                )?;
                return Ok(conn.last_insert_rowid());
            }
            let changed = conn.execute(
                "UPDATE booking_pages
                 SET slug = coalesce(?3, slug), title = ?4, note = ?5, minutes = ?6, account_id = ?7, location = ?8, timezone = ?9,
                     days = ?10, from_hour = ?11, to_hour = ?12, gap_minutes = ?13, notice_hours = ?14, horizon_days = ?15, active = ?16
                 WHERE id = ?1 AND user_id = ?2",
                params![
                    id,
                    user_id,
                    slug,
                    title,
                    note,
                    minutes,
                    edit.account_id,
                    location,
                    timezone,
                    days,
                    from_hour,
                    to_hour,
                    edit.gap_minutes.clamp(0, 120),
                    edit.notice_hours.clamp(0, 720),
                    edit.horizon_days.clamp(1, MAX_HORIZON),
                    edit.active as i64
                ],
            )?;
            anyhow::ensure!(changed == 1, crate::i18n::told("told_meet_none"));
            Ok(id)
        })
    }

    /// Removes a page. Meetings booked through it stay.
    pub fn drop_booking_page(&self, user_id: i64, id: i64) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.execute("DELETE FROM booking_pages WHERE id = ?1 AND user_id = ?2", params![id, user_id])? == 1))
    }

    /// When the person is busy: the spans of meetings from their calendar between
    /// `from` and `to`. Cancelled ones and those answered "no" do not
    /// count; recurring ones are expanded.
    pub fn busy_between(&self, user_id: i64, from: i64, to: i64) -> Result<Vec<(i64, i64)>> {
        // A meeting that started before the span may reach into it.
        let early = from - 86_400;
        let mut busy = Vec::new();
        for event in self.events_between(user_id, early, to)? {
            if event.cancelled || event.answer == "no" {
                continue;
            }
            let length = event.ends_at.map(|end| end - event.starts_at).filter(|length| *length > 0).unwrap_or(3600);
            for start in crate::recur::occurrences(event.starts_at, &event.rrule, early, to) {
                if start + length > from {
                    busy.push((start, start + length));
                }
            }
        }
        busy.sort_unstable();
        Ok(busy)
    }

    /// Books a guest. Refused if the owner already has a booking for that
    /// time: two people could pick one slot in the same second, and the second
    /// must learn about it here, not from the calendar.
    pub fn add_booking(&self, page: &Page, new: &NewBooking) -> Result<i64> {
        self.with_conn(|conn| {
            let taken: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM bookings
                                WHERE user_id = ?1 AND cancelled_at IS NULL AND starts_at < ?3 AND ends_at > ?2)",
                params![page.user_id, new.starts_at, new.ends_at],
                |row| row.get(0),
            )?;
            anyhow::ensure!(!taken, crate::i18n::told("told_meet_taken"));
            conn.execute(
                "INSERT INTO bookings (page_id, user_id, event_uid, name, email, note, starts_at, ends_at, prospect_id, cancel_hash, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    page.id,
                    page.user_id,
                    new.event_uid,
                    new.name.trim(),
                    new.email.trim().to_lowercase(),
                    new.note.trim(),
                    new.starts_at,
                    new.ends_at,
                    new.prospect_id,
                    fingerprint(&new.cancel_token),
                    now()
                ],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// How many bookings the page accepted in the last hour.
    pub fn bookings_last_hour(&self, page_id: i64) -> Result<i64> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM bookings WHERE page_id = ?1 AND created_at > ?2", params![page_id, now() - 3600], |row| row.get(0))?))
    }

    /// A person's upcoming bookings, nearest first.
    pub fn bookings_ahead(&self, user_id: i64, from: i64, limit: i64) -> Result<Vec<Booking>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {BOOKING} FROM bookings b WHERE b.user_id = ?1 AND b.cancelled_at IS NULL AND b.ends_at > ?2 ORDER BY b.starts_at, b.id LIMIT ?3"
            ))?;
            let rows = stmt.query_map(params![user_id, from, limit], read_booking)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// A booking by the "cancel" link secret.
    pub fn booking_by_cancel(&self, token: &str) -> Result<Option<Booking>> {
        self.with_conn(|conn| {
            Ok(conn.query_row(&format!("SELECT {BOOKING} FROM bookings b WHERE b.cancel_hash = ?1"), params![fingerprint(token)], read_booking).optional()?)
        })
    }

    /// A booking by the calendar meeting: if the meeting is cancelled, so is the booking.
    pub fn booking_by_event(&self, user_id: i64, event_uid: &str) -> Result<Option<Booking>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(&format!("SELECT {BOOKING} FROM bookings b WHERE b.user_id = ?1 AND b.event_uid = ?2"), params![user_id, event_uid], read_booking)
                .optional()?)
        })
    }

    /// Cancels a booking. `false` means it is already cancelled.
    pub fn cancel_booking(&self, id: i64) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.execute("UPDATE bookings SET cancelled_at = ?1 WHERE id = ?2 AND cancelled_at IS NULL", params![now(), id])? == 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::MasterKey;
    use crate::store::models::{Role, Security};
    use crate::store::users::NewAccount;

    fn stand() -> (Store, i64, i64) {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let account = store
            .create_account(
                &MasterKey::for_tests(),
                &NewAccount {
                    user_id: user,
                    label: "Derek".into(),
                    email: "derek@fornax.test".into(),
                    color: "#000000".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_security: Security::Tls,
                    imap_user: "derek@fornax.test".into(),
                    imap_password: "p".into(),
                    smtp_host: "127.0.0.1".into(),
                    smtp_port: 465,
                    smtp_security: Security::Tls,
                    smtp_user: "derek@fornax.test".into(),
                    smtp_password: "p".into(),
                    imap_trust: None,
                    smtp_trust: None,
                },
            )
            .unwrap();
        (store, user, account)
    }

    fn edit(account: i64) -> PageEdit {
        PageEdit {
            title: "  Intro call,   30 minutes ".into(),
            minutes: 30,
            account_id: account,
            timezone: "Europe/Moscow".into(),
            days: vec![1, 2, 3, 4, 5],
            from_hour: 10,
            to_hour: 18,
            notice_hours: 4,
            horizon_days: 14,
            active: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_booking_page_is_created_with_its_fields_in_order() {
        let (store, user, account) = stand();
        let other = store.create_user("other", "long-enough-pass", Role::User).unwrap();

        let id = store.save_booking_page(user, 0, &edit(account), "ru").unwrap();
        let page = store.booking_page(user, id).unwrap().unwrap();
        // The name in the address is made up by itself; the title is reduced to one line.
        assert_eq!((page.title.as_str(), page.slug.len(), page.minutes, page.zone().name()), ("Intro call, 30 minutes", 10, 30, "Europe/Moscow"));
        assert_eq!(store.booking_page_by_slug(&page.slug.to_uppercase()).unwrap().map(|found| found.id), Some(id));

        // One's own name: lowercase, without garbage; a taken or reserved one does not fit.
        let named = PageEdit { slug: " Derek_Intro ".into(), minutes: 77, from_hour: 9, to_hour: 12, ..edit(account) };
        store.save_booking_page(user, id, &named, "ru").unwrap();
        let page = store.booking_page(user, id).unwrap().unwrap();
        assert_eq!((page.slug.as_str(), page.minutes, page.from_hour, page.to_hour), ("derek-intro", 30, 9, 12));
        let second = store.save_booking_page(user, 0, &edit(account), "ru").unwrap();
        assert!(store.save_booking_page(user, second, &PageEdit { slug: "derek-intro".into(), ..edit(account) }, "ru").is_err());
        for bad in ["ab", "cancel", "über-uns", "-edge", "a/b"] {
            assert!(store.save_booking_page(user, second, &PageEdit { slug: bad.into(), ..edit(account) }, "ru").is_err(), "{bad}");
        }
        // An edit without a name does not touch the previous name.
        store.save_booking_page(user, id, &edit(account), "ru").unwrap();
        assert_eq!(store.booking_page(user, id).unwrap().unwrap().slug, "derek-intro");

        // Without a title, without days, with hours backwards and with someone else's mailbox: refused.
        assert!(store.save_booking_page(user, 0, &PageEdit { title: " ".into(), ..edit(account) }, "ru").is_err());
        assert!(store.save_booking_page(user, 0, &PageEdit { days: vec![9], ..edit(account) }, "ru").is_err());
        assert!(store.save_booking_page(user, 0, &PageEdit { from_hour: 18, to_hour: 10, ..edit(account) }, "ru").is_err());
        assert!(store.save_booking_page(other, 0, &edit(account), "ru").is_err());
        // Someone else's page cannot be edited or removed.
        assert!(store.save_booking_page(other, id, &edit(account), "ru").is_err());
        assert!(!store.drop_booking_page(other, id).unwrap());
        assert!(store.drop_booking_page(user, id).unwrap());
        assert_eq!(store.booking_pages(user).unwrap().len(), 1);
    }

    #[test]
    fn busy_time_comes_from_the_calendar_without_cancelled_ones() {
        let (store, user, _) = stand();
        let meet = |uid: &str, start: i64, end: Option<i64>, rrule: &str| {
            let invite = crate::ics::Invite {
                summary: "Meeting".into(),
                starts_at: Some(start),
                ends_at: end,
                method: "REQUEST".into(),
                uid: uid.into(),
                rrule: rrule.into(),
                ..Default::default()
            };
            store.upsert_event(user, None, &invite).unwrap();
        };
        let day = 86_400;
        let base = 1_800_000_000 - 1_800_000_000 % day;
        meet("a", base + 10 * 3600, Some(base + 11 * 3600), "");
        // Without an end: one hour.
        meet("b", base + 14 * 3600, None, "");
        // Started the evening before and reaches into the day.
        meet("c", base - 3600, Some(base + 1800), "");
        // A cancelled one and a declined one take no time.
        meet("d", base + 16 * 3600, Some(base + 17 * 3600), "");
        meet("e", base + 18 * 3600, Some(base + 19 * 3600), "");
        store.with_conn(|conn| Ok(conn.execute("UPDATE events SET cancelled = 1 WHERE uid = 'd'", [])?)).unwrap();
        store.set_event_answer(user, "e", "no").unwrap();

        let busy = store.busy_between(user, base, base + day).unwrap();
        assert_eq!(busy, vec![(base - 3600, base + 1800), (base + 10 * 3600, base + 11 * 3600), (base + 14 * 3600, base + 15 * 3600)]);
        // Every day at ten: seven such in a week.
        meet("f", base + 2 * day + 10 * 3600, Some(base + 2 * day + 10 * 3600 + 1800), "FREQ=DAILY");
        assert_eq!(store.busy_between(user, base + 2 * day, base + 9 * day).unwrap().len(), 7);
    }

    #[test]
    fn one_time_is_booked_by_one() {
        let (store, user, account) = stand();
        let id = store.save_booking_page(user, 0, &edit(account), "ru").unwrap();
        let page = store.booking_page(user, id).unwrap().unwrap();
        let at = now() + 86_400;
        let guest = |name: &str, start: i64, token: &str| NewBooking {
            name: name.into(),
            email: format!("{name}@Guest.test"),
            note: String::new(),
            starts_at: start,
            ends_at: start + 1800,
            prospect_id: None,
            event_uid: format!("{name}@mailrust"),
            cancel_token: token.into(),
        };
        let first = store.add_booking(&page, &guest("olga", at, "secret-one")).unwrap();
        // The same time and an overlapping time are refused; back to back is fine.
        assert!(store.add_booking(&page, &guest("petr", at, "secret-two")).is_err());
        assert!(store.add_booking(&page, &guest("petr", at + 900, "secret-two")).is_err());
        store.add_booking(&page, &guest("petr", at + 1800, "secret-two")).unwrap();
        assert_eq!(store.bookings_last_hour(page.id).unwrap(), 2);

        let ahead = store.bookings_ahead(user, now(), 10).unwrap();
        assert_eq!(ahead.iter().map(|b| (b.name.as_str(), b.email.as_str(), b.page_title.as_str())).collect::<Vec<_>>(),
                   vec![("olga", "olga@guest.test", "Intro call, 30 minutes"), ("petr", "petr@guest.test", "Intro call, 30 minutes")]);

        // Cancelling is by the link secret; the database does not hold the secret itself.
        let found = store.booking_by_cancel("secret-one").unwrap().unwrap();
        assert_eq!(found.id, first);
        assert!(store.booking_by_cancel("secret-zero").unwrap().is_none());
        let kept: i64 = store.with_conn(|conn| Ok(conn.query_row("SELECT count(*) FROM bookings WHERE cancel_hash LIKE '%secret%'", [], |row| row.get(0))?)).unwrap();
        assert_eq!(kept, 0);
        assert!(store.cancel_booking(first).unwrap() && !store.cancel_booking(first).unwrap());
        // A cancelled booking frees the time.
        store.add_booking(&page, &guest("ira", at, "secret-three")).unwrap();
        assert_eq!(store.bookings_ahead(user, now(), 10).unwrap().len(), 2);
        // The page was removed: the bookings stayed, only without its title.
        store.drop_booking_page(user, id).unwrap();
        assert_eq!(store.bookings_ahead(user, now(), 10).unwrap()[0].page_title, "");
    }
}
