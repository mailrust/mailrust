// SPDX-License-Identifier: AGPL-3.0-only
//! The weekly report by email.
//!
//! Analytics is opened when someone remembers it. The report comes by itself: on
//! Monday morning "Inbox" holds an email with the totals of the past week,
//! the same numbers as on screen, with the same comparison to the week before
//! it.
//!
//! The email is not sent but placed: the client itself writes it into the "Inbox"
//! of the chosen mailbox. Neither a foreign server nor a spam filter takes part in this,
//! and "the report did not arrive" cannot happen.
//!
//! Here is when to place it and what to write. The numbers themselves are computed by the analytics screen
//! (`api::analytics::week`): in the email and on screen they come from one place.

use anyhow::{Context, Result};
use chrono::{Offset, Timelike};

use crate::analytics::Tile;
use crate::crypto::MasterKey;
use crate::imap::pool::ImapPool;
use crate::store::Store;
use crate::when::Dict;

/// Which mailbox the person expects the report in, as a mailbox id. No record means the report is off.
const KEY_BOX: &str = "report_weekly";
/// The person's zone: the one in which they turned the report on.
const KEY_ZONE: &str = "report_zone";
/// Which week's report has already been placed: the day number of its Monday.
const KEY_SENT: &str = "report_sent";

/// From which hour on Monday the report is placed: it waits for the person at the start
/// of the day instead of waking them at midnight.
const MORNING: u32 = 8;

/// The Monday of the week the day lies in. Days are counted from the first
/// of January 1970, and that was a Thursday.
pub fn monday_of(day: i64) -> i64 {
    day - (day + 3).rem_euclid(7)
}

/// Which week's report is due: the current Monday, if its report is not
/// placed yet and Monday morning has come. A client that stood switched off
/// on Monday places the report when it comes up: the week is not lost.
pub fn due(day: i64, hour: u32, sent: Option<i64>) -> Option<i64> {
    let monday = monday_of(day);
    if (day == monday && hour < MORNING) || sent.is_some_and(|sent| sent >= monday) {
        return None;
    }
    Some(monday)
}

/// The current local day and hour, and by how many seconds the zone is shifted from
/// Greenwich. Without the person's zone, by the server's clock.
pub fn local_now(zone: Option<chrono_tz::Tz>) -> (i64, u32, i64) {
    let now = chrono::Utc::now();
    let (date, hour, shift) = match zone {
        Some(zone) => {
            let local = now.with_timezone(&zone);
            (local.date_naive(), local.hour(), i64::from(local.offset().fix().local_minus_utc()))
        }
        None => {
            let local = now.with_timezone(&chrono::Local);
            (local.date_naive(), local.hour(), i64::from(local.offset().fix().local_minus_utc()))
        }
    };
    ((date - chrono::NaiveDate::default()).num_days(), hour, shift)
}

/// How the report is set up for the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setup {
    pub account_id: i64,
    pub zone: Option<chrono_tz::Tz>,
    pub sent: Option<i64>,
}

/// The person's report setting. `None` means the report is off.
pub fn setup(store: &Store, user_id: i64) -> Result<Option<Setup>> {
    let Some(account_id) = store.user_setting(user_id, KEY_BOX)?.and_then(|raw| raw.parse::<i64>().ok()) else {
        return Ok(None);
    };
    Ok(Some(Setup {
        account_id,
        zone: store.user_setting(user_id, KEY_ZONE)?.and_then(|raw| crate::when::parse_zone(&raw)),
        sent: store.user_setting(user_id, KEY_SENT)?.and_then(|raw| raw.parse::<i64>().ok()),
    }))
}

/// Turns the report on: from this week, into this mailbox, in this zone.
///
/// The current week is marked at once: its report will come next Monday,
/// when it ends. A report for the previous week is not placed retroactively: it
/// was not asked for while that week was running.
pub fn turn_on(store: &Store, user_id: i64, account_id: i64, zone: &str) -> Result<()> {
    let zone = crate::when::parse_zone(zone);
    store.set_user_setting(user_id, KEY_BOX, Some(&account_id.to_string()))?;
    store.set_user_setting(user_id, KEY_ZONE, zone.map(|zone| zone.name()))?;
    store.set_user_setting(user_id, KEY_SENT, Some(&monday_of(local_now(zone).0).to_string()))
}

pub fn turn_off(store: &Store, user_id: i64) -> Result<()> {
    for key in [KEY_BOX, KEY_ZONE, KEY_SENT] {
        store.set_user_setting(user_id, key, None)?;
    }
    Ok(())
}

/// A report section: an analytics tab and its main numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub title: String,
    pub tiles: Vec<Tile>,
}

/// The finished email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Letter {
    pub subject: String,
    pub text: String,
    pub html: String,
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Writes the email: section by section, number by number, both as text and as
/// markup. The markup is simple, with styles right in it: the email is read in
/// any program, and an email has no stylesheet of its own.
pub fn compose(sections: &[Section], range: &str, link: &str, dict: &Dict) -> Letter {
    let word = |key: &str| dict.get(key).cloned().unwrap_or_default();
    let title = word("weekly_subject").replace("{range}", range);

    let mut text = format!("{title}\n{}\n", word("weekly_vs"));
    let mut html = format!(
        // Its own background and margins: in a dark theme the mail program puts
        // the email on a white backing, and without margins the text would stick to its edge.
        "<div style=\"font-family:-apple-system,'Segoe UI',Helvetica,Arial,sans-serif;font-size:14px;line-height:1.45;color:#111113;\
         background:#ffffff;max-width:560px;padding:16px\">\
         <h1 style=\"font-size:18px;line-height:1.3;margin:0 0 4px\">{}</h1>\
         <p style=\"margin:0;color:#63636a\">{}</p>",
        escape(&title),
        escape(&word("weekly_vs"))
    );
    for section in sections {
        text.push_str(&format!("\n{}\n", section.title));
        html.push_str(&format!(
            "<h2 style=\"font-size:12px;line-height:1.3;letter-spacing:.06em;text-transform:uppercase;color:#63636a;margin:24px 0 4px\">{}</h2>\
             <table role=\"presentation\" cellspacing=\"0\" cellpadding=\"0\" style=\"border-collapse:collapse;width:100%\">",
            escape(&section.title)
        ));
        for tile in &section.tiles {
            // What stands next to the number: how much it changed and what it was counted from.
            let aside = [tile.delta.as_str(), tile.note.as_str()].iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join(" · ");
            text.push_str(&format!("  {}: {}{}\n", tile.label, tile.value, if aside.is_empty() { String::new() } else { format!(" ({aside})") }));
            html.push_str(&format!(
                "<tr><td style=\"padding:7px 0;border-bottom:1px solid #e7e7e3\">{}</td>\
                 <td style=\"padding:7px 0 7px 12px;border-bottom:1px solid #e7e7e3;text-align:right;font-weight:600;white-space:nowrap\">{}</td>\
                 <td style=\"padding:7px 0 7px 12px;border-bottom:1px solid #e7e7e3;text-align:right;color:#63636a;font-size:12px;white-space:nowrap;width:124px\">{}</td></tr>",
                escape(&tile.label),
                escape(&tile.value),
                escape(&aside)
            ));
        }
        html.push_str("</table>");
    }
    text.push_str(&format!("\n{}: {link}\n\n{}\n", word("weekly_open"), word("weekly_foot")));
    html.push_str(&format!(
        "<p style=\"margin:24px 0 0\"><a href=\"{}\" style=\"color:#111113\">{}</a></p>\
         <p style=\"margin:16px 0 0;font-size:12px;color:#63636a\">{}</p></div>",
        escape(link),
        escape(&word("weekly_open")),
        escape(&word("weekly_foot"))
    ));
    Letter { subject: title, text, html }
}

/// Computes and places the report for the seven days ending on day `last` into
/// the "Inbox" of the person's mailbox.
pub async fn deliver(store: &Store, key: &MasterKey, pool: &ImapPool, user_id: i64, account_id: i64, last: i64, shift: i64) -> Result<()> {
    let account = store.list_accounts(user_id)?.into_iter().find(|account| account.id == account_id).context("the mailbox for the report no longer exists")?;
    let locale = store.locale_of(user_id);
    let dict = crate::i18n::dictionary(locale);

    // The count is a second of database work: off to the side, as on screen.
    let (sections, range) = {
        let (store, dict) = (store.clone(), dict.clone());
        tokio::task::spawn_blocking(move || crate::api::analytics::week(&store, user_id, last, shift, &dict, locale)).await??
    };
    let link = format!("{}/analytics?days=7", crate::outreach::public_base());
    let letter = compose(&sections, &range, &link, &dict);
    let raw = crate::smtp::build_notice("mailrust", &account.email, &letter.subject, &letter.text, &letter.html, "report")?;

    let config = crate::mailops::imap_config(store, key, &account)?;
    let mut session = pool.acquire(account.id).await;
    let path = crate::mailops::ensure_folder(store, &mut session, &config, &account, crate::store::models::FolderRole::Inbox).await?;
    // Without flags: the report lands unread, like any new email.
    session.append_as(&config, &path, &raw, "()", None).await
}

/// A pass: whoever is due gets the report for the past week.
pub async fn pass(store: &Store, key: &MasterKey, pool: &ImapPool) -> Result<usize> {
    let mut delivered = 0;
    for user_id in store.users_with_setting(KEY_BOX)? {
        let Some(setup) = setup(store, user_id)? else { continue };
        let (day, hour, shift) = local_now(setup.zone);
        let Some(monday) = due(day, hour, setup.sent) else { continue };
        // The mailbox was removed or access to it revoked: there is nowhere to place it. The report
        // is turned off: knocking on a closed door every ten minutes is pointless.
        if !store.list_accounts(user_id)?.iter().any(|account| account.id == setup.account_id) {
            tracing::warn!("weekly report: user {user_id} no longer has mailbox {}, report turned off", setup.account_id);
            turn_off(store, user_id)?;
            continue;
        }
        match deliver(store, key, pool, user_id, setup.account_id, monday - 1, shift).await {
            Ok(()) => {
                store.set_user_setting(user_id, KEY_SENT, Some(&monday.to_string()))?;
                delivered += 1;
            }
            // It did not work: we will try on the next pass: the week is not lost.
            Err(e) => tracing::warn!("weekly report to user {user_id} not delivered: {e:#}"),
        }
    }
    Ok(delivered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::Words;

    fn day(y: i32, m: u32, d: u32) -> i64 {
        (chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap() - chrono::NaiveDate::default()).num_days()
    }

    #[test]
    fn the_report_is_placed_on_monday_morning_and_once_a_week() {
        let (sunday, monday, tuesday) = (day(2026, 10, 11), day(2026, 10, 12), day(2026, 10, 13));
        assert_eq!((monday_of(monday), monday_of(tuesday), monday_of(sunday)), (monday, monday, day(2026, 10, 5)));
        assert_eq!(monday_of(0), -3);

        // The week is marked when turned on: no report until it ends.
        assert_eq!(due(sunday, 23, Some(day(2026, 10, 5))), None);
        // Monday: before eight in the morning is too early, from eight it is due.
        assert_eq!(due(monday, 7, Some(day(2026, 10, 5))), None);
        assert_eq!(due(monday, 8, Some(day(2026, 10, 5))), Some(monday));
        // Placed: quiet until next Monday.
        assert_eq!((due(monday, 9, Some(monday)), due(tuesday, 12, Some(monday)), due(day(2026, 10, 18), 23, Some(monday))), (None, None, None));
        assert_eq!(due(day(2026, 10, 19), 8, Some(monday)), Some(day(2026, 10, 19)));
        // The client stood switched off on Monday: it places the report on Tuesday.
        assert_eq!(due(tuesday, 3, Some(day(2026, 10, 5))), Some(monday));
        // No mark at all: we place it, but also not before Monday morning.
        assert_eq!((due(monday, 2, None), due(monday, 10, None)), (None, Some(monday)));
    }

    #[test]
    fn the_report_is_turned_on_into_its_mailbox_and_off_without_a_trace() {
        let store = Store::open_in_memory().unwrap();
        let derek = store.create_user("derek", "long-enough-pass", crate::store::models::Role::Admin).unwrap();
        let olga = store.create_user("olga", "long-enough-pass", crate::store::models::Role::User).unwrap();
        assert_eq!(setup(&store, derek).unwrap(), None);

        turn_on(&store, derek, 7, "Europe/Moscow").unwrap();
        let on = setup(&store, derek).unwrap().unwrap();
        // The current week is marked at once: its report will come when it ends.
        assert_eq!((on.account_id, on.zone, on.sent), (7, Some(chrono_tz::Europe::Moscow), Some(monday_of(local_now(on.zone).0))));
        assert_eq!(due(local_now(on.zone).0, 12, on.sent), None);
        assert_eq!((store.users_with_setting(KEY_BOX).unwrap(), setup(&store, olga).unwrap()), (vec![derek], None));

        // A zone that does not exist is the server's zone, not a refusal.
        turn_on(&store, olga, 9, "Mars/Olympus").unwrap();
        assert_eq!(setup(&store, olga).unwrap().unwrap().zone, None);
        // A disabled person does not expect a report.
        store.with_conn(|conn| Ok(conn.execute("UPDATE users SET is_active = 0 WHERE id = ?1", [olga])?)).unwrap();
        assert_eq!(store.users_with_setting(KEY_BOX).unwrap(), vec![derek]);

        turn_off(&store, derek).unwrap();
        assert_eq!((setup(&store, derek).unwrap(), store.user_setting(derek, KEY_SENT).unwrap(), store.user_setting(derek, KEY_ZONE).unwrap()), (None, None, None));
    }

    #[test]
    fn the_email_repeats_the_screen_numbers_as_text_and_markup() {
        let dict: Dict = [
            ("weekly_subject", "Mail this week: {range}"),
            ("weekly_vs", "Changes are against the week before."),
            ("weekly_open", "Open analytics"),
            ("weekly_foot", "The report comes on Mondays."),
            ("stats_of", "of"),
            ("stats_pp", "pp"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        let w = Words { dict: &dict, locale: "en" };
        let sections = vec![
            Section {
                title: "Mail".into(),
                tiles: vec![Tile::count("came", "Received".into(), 1200, 1000, &w), Tile::share("replied", "Replied".into(), (30, 40), (20, 40), &w)],
            },
            Section { title: "A&B <script>".into(), tiles: vec![Tile::plain("x", "Subscribed".into(), 5, &w)] },
        ];
        let letter = compose(&sections, "Oct 5–11", "https://mail.example/analytics?days=7", &dict);

        assert_eq!(letter.subject, "Mail this week: Oct 5–11");
        assert_eq!(
            letter.text,
            "Mail this week: Oct 5–11\nChanges are against the week before.\n\nMail\n  Received: 1,200 (+20%)\n  Replied: 75% (+25 pp · 30 of 40)\n\
             \nA&B <script>\n  Subscribed: 5\n\nOpen analytics: https://mail.example/analytics?days=7\n\nThe report comes on Mondays.\n"
        );
        // The markup has the same numbers, and foreign text does not become markup.
        for needle in ["<h1", "Mail this week: Oct 5–11", ">Received</td>", ">1,200</td>", ">+20%</td>", ">75%</td>", ">+25 pp · 30 of 40</td>",
                       "A&amp;B &lt;script&gt;", "href=\"https://mail.example/analytics?days=7\"", "The report comes on Mondays."] {
            assert!(letter.html.contains(needle), "{needle}");
        }
        assert!(!letter.html.contains("<script>") && letter.html.matches("<tr>").count() == 3 && letter.html.matches("<table").count() == 2);
        // No sections: the email is still an email: a heading and a link.
        let empty = compose(&[], "Oct 5–11", "https://mail.example/analytics?days=7", &dict);
        assert!(empty.text.contains("Open analytics") && !empty.html.contains("<table"));
    }
}
