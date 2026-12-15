// SPDX-License-Identifier: AGPL-3.0-only
//! The page shell: what is the same on all screens.
//!
//! The sidebar is one for the whole product, but each screen used to collect
//! the data for it by itself, by hand and in its own way: the calendar gave zero
//! unread, outreach an empty list of labels, "Today" drew a completely
//! different panel. Hence navigation that changed from screen to screen,
//! and "All mailboxes" highlighted even in the settings.
//!
//! Now the panel is assembled here and only here. A screen reports one thing:
//! which item is open now.

use axum_extra::extract::cookie::CookieJar;
use serde::Serialize;

use super::{AppState, PageContext};
use crate::store::models::Role;
use crate::store::users::User;

/// How many tones the palette of mailboxes, labels and avatars has. The colours themselves live in
/// the styles (`--tone-1` … `--tone-8`): they differ between the light and dark themes,
/// and the server has no need to know them.
pub const TONES: i64 = 8;

/// A tone by record id.
///
/// By id, not by position in the list: a mailbox was deleted from the middle, and
/// the others' colours did not shift.
pub fn tone_of(id: i64) -> i64 {
    (id - 1).rem_euclid(TONES) + 1
}

/// A tone by string, for a sender's avatar. One address always has one tone.
pub fn tone_of_text(text: &str) -> i64 {
    let sum: i64 = text.bytes().map(i64::from).sum();
    sum.rem_euclid(TONES) + 1
}

const THEME_COOKIE: &str = "mailrust_theme";
const DENSITY_COOKIE: &str = "mailrust_density";
const READER_COOKIE: &str = "mailrust_reader";
const AFTER_COOKIE: &str = "mailrust_after";
const CORNER_COOKIE: &str = "mailrust_corner";
const PLATE_COOKIE: &str = "mailrust_plate";
const GRACE_COOKIE: &str = "mailrust_grace";
const TABS_COOKIE: &str = "mailrust_tabs";
const SWIPE_RIGHT_COOKIE: &str = "mailrust_swiperight";
const SWIPE_LEFT_COOKIE: &str = "mailrust_swipeleft";

/// How many seconds are given for undo if the person did not choose.
pub const GRACE_DEFAULT: i64 = 10;

/// The look: theme, list density and email panel size.
///
/// It comes in a cookie and is put into the markup by the server, before the first paint and
/// without a script. Earlier a script in the page head did it from localStorage;
/// because of it the page could not forbid inline scripts entirely.
#[derive(Serialize, Clone, Copy)]
pub struct Look {
    pub theme: &'static str,
    pub density: &'static str,
    /// The email beside the list or over everything except the sidebar. This must be
    /// known before the first paint: otherwise an expanded panel would first be drawn
    /// narrow on every page load and stretch before the eyes.
    pub reader: &'static str,
    /// What to show when the open email was removed (archived, trashed,
    /// snoozed): `list` goes back to the list, `next` opens the next one.
    pub after: &'static str,
    /// In which corner the action result lines pop up.
    pub corner: &'static str,
    /// In what style: `bold` uses the colours of the opposite theme, so that the line
    /// cannot be missed; `quiet` looks like the other panels.
    pub plate: &'static str,
    /// How many seconds are given for undo: the "undo" button hangs that long, and
    /// the email waits in the queue that long before leaving. A string, like
    /// everything else here, since it is a markup attribute value.
    pub grace: &'static str,
    /// Whether to split the inbox into tabs by email kind: `on` gives "Primary",
    /// "Newsletters", "Notifications"; `off` gives one list, as before.
    pub tabs: &'static str,
    /// What a swipe on an email row does on a phone: right and left.
    /// The value is an action name or `none`.
    pub swiperight: &'static str,
    pub swipeleft: &'static str,
}

impl Look {
    /// The undo time as a number, for those who count rather than draw.
    pub fn grace_secs(&self) -> i64 {
        self.grace.parse().unwrap_or(GRACE_DEFAULT)
    }

    /// The inbox is split into tabs.
    pub fn tabbed(&self) -> bool {
        self.tabs == "on"
    }
}

/// What can be assigned to a swipe on an email row.
const SWIPES: &[&str] = &["archive", "trash", "read", "flag", "snooze", "none"];

pub fn look(jar: &CookieJar) -> Look {
    let pick = |name: &str, known: &[&'static str], fallback: &'static str| -> &'static str {
        jar.get(name)
            .and_then(|c| known.iter().find(|k| **k == c.value()).copied())
            .unwrap_or(fallback)
    };

    Look {
        theme: pick(THEME_COOKIE, &["auto", "dark", "light"], "auto"),
        density: pick(DENSITY_COOKIE, &["compact", "cozy", "roomy"], "cozy"),
        reader: pick(READER_COOKIE, &["side", "wide"], "side"),
        after: pick(AFTER_COOKIE, &["list", "next"], "list"),
        corner: pick(
            CORNER_COOKIE,
            &["bottom-right", "bottom", "bottom-left", "top-right", "top", "top-left"],
            "bottom-right",
        ),
        plate: pick(PLATE_COOKIE, &["bold", "quiet"], "bold"),
        // Only from the list: the time comes in a cookie, and it decides when
        // the email leaves: "0" or "100000" must not get here.
        grace: pick(GRACE_COOKIE, &["5", "10", "20", "30"], "10"),
        tabs: pick(TABS_COOKIE, &["on", "off"], "on"),
        swiperight: pick(SWIPE_RIGHT_COOKIE, SWIPES, "archive"),
        swipeleft: pick(SWIPE_LEFT_COOKIE, SWIPES, "trash"),
    }
}

#[derive(Serialize)]
pub struct ShellAccount {
    pub id: i64,
    pub label: String,
    /// A short name for a list row: the mailbox's own name, and if it was not
    /// given, the domain. In a list of forty mailboxes it is the domain that tells them apart, and
    /// repeating "info@" before it on every row is pointless.
    pub short: String,
    pub email: String,
    pub tone: i64,
    pub unread: i64,
    /// The last sync ended with an error.
    pub broken: bool,
}

#[derive(Serialize)]
pub struct ShellLabel {
    pub id: i64,
    pub name: String,
    pub tone: i64,
    pub count: i64,
}

#[derive(Serialize)]
pub struct ShellFolder {
    pub id: i64,
    pub name: String,
    pub unseen: i64,
}

#[derive(Serialize)]
pub struct ShellSearch {
    pub id: i64,
    pub name: String,
    pub query: String,
}

#[derive(Serialize)]
pub struct Shell {
    /// The open item: `inbox`, `flagged`, `today`, `calendar`, `settings`,
    /// `label:3`, `folder:7`, `account:2`…
    pub active: String,
    /// The mailbox id if a single mailbox view is open, otherwise zero. By it
    /// the "Compose" button knows on whose behalf to start the email.
    pub open_box: i64,
    pub look: Look,

    /// The person's own id: "take it" means assigning it to them.
    pub user_id: i64,
    pub user_name: String,
    pub user_initial: String,
    pub user_tone: i64,
    pub avatar: String,
    pub is_admin: bool,

    pub unread: i64,
    pub snoozed: i64,
    pub outbox: i64,
    pub drafts: i64,
    pub overdue: i64,
    /// How many conversations are assigned to the person, in shared mailboxes.
    pub assigned: i64,
    /// How many tasks the person has in progress, and whether any of them
    /// are overdue: then the number in the panel stands like an unread count.
    pub tasks_open: i64,
    pub tasks_late: bool,
    /// How many agent emails wait for the person's confirmation.
    pub agents_waiting: i64,
    /// Whether the person has a shared mailbox: one someone else also
    /// has access to: its lists show who took what and what is being discussed.
    pub team: bool,
    /// Whether emails are assigned anywhere: at least two people reply in a mailbox, and
    /// the person is one of them. Without this there is no "Assigned to me" item.
    pub assignable: bool,

    /// When mail was last synced with the servers, already in words.
    /// Empty means never yet.
    pub synced: String,
    /// How many mailboxes are not answering.
    pub broken: i64,
    /// This is the demo: the panel has a reminder that it is shared and gets reset.
    pub demo: bool,
    /// The seller's installation, and the person is its administrator: the "Licenses" item.
    pub vendor: bool,
    /// The version mailrust was just updated to, shown to the person once. Empty otherwise.
    pub news: String,
    /// The running version: the demo shows it under its reminder.
    pub version: &'static str,

    pub accounts: Vec<ShellAccount>,
    pub labels: Vec<ShellLabel>,
    pub folders: Vec<ShellFolder>,
    pub searches: Vec<ShellSearch>,
}

/// Assembles the shell.
///
/// None of the queries may bring the page down: a panel without a counter is
/// an annoyance, a page with error 500 because of a counter is a breakage.
pub fn build(state: &AppState, user: &User, ctx: &PageContext, active: &str) -> Shell {
    // We remember which language the person reads in: background work will tell
    // them "an email was assigned to you" in their words. Only a change goes to the database.
    if state.presence.speaks(user.id, ctx.locale) {
        if let Err(e) = state.store.set_locale(user.id, ctx.locale) {
            tracing::warn!("language of user {} not saved: {e:#}", user.login);
        }
    }
    let store = &state.store;
    // The inbox is split into tabs: the number at "Inbox" and at the mailboxes
    // counts "Primary", as in Gmail: it is about emails from people, not
    // newsletters nobody hurries to read.
    let unread_by = store.unread_by_account(user.id, ctx.look.tabbed()).unwrap_or_default();
    let label_counts = store.label_counts(user.id).unwrap_or_default();

    let listed = store.list_accounts(user.id).unwrap_or_default();

    // Mail freshness is by the most lagging of the working mailboxes: "updated
    // a minute ago" must not be true only for one of forty-five.
    let synced = listed
        .iter()
        .filter(|a| a.sync_enabled && a.last_error.as_deref().is_none_or(|e| e.trim().is_empty()))
        .filter_map(|a| a.last_sync_at)
        .min()
        .map(|at| crate::when::brief(at, &ctx.dict))
        .unwrap_or_default();

    let domains: Vec<String> = listed.iter().map(|a| domain_of(&a.email)).collect();

    let accounts: Vec<ShellAccount> = listed
        .into_iter()
        .map(|a| ShellAccount {
            unread: unread_by
                .iter()
                .find(|(id, _)| *id == a.id)
                .map(|(_, count)| *count)
                .unwrap_or(0),
            tone: tone_of(a.id),
            broken: a.last_error.as_deref().is_some_and(|e| !e.trim().is_empty()),
            short: short_name(&a.label, &a.email, &domains),
            id: a.id,
            label: a.label,
            email: a.email,
        })
        .collect();

    let name = if user.display_name.trim().is_empty() {
        user.login.clone()
    } else {
        user.display_name.clone()
    };
    let task_counts = store.task_counts(user.id, chrono::Utc::now().timestamp());

    Shell {
        active: active.to_string(),
        open_box: active
            .strip_prefix("account:")
            .and_then(|id| id.parse().ok())
            .unwrap_or(0),
        look: ctx.look,
        synced,
        broken: accounts.iter().filter(|a| a.broken).count() as i64,
        demo: crate::demo::on(),
        vendor: matches!(user.role, Role::Admin) && crate::license::vendor(),
        // The demo always runs the latest version and is shared by everyone: no one-time note there.
        news: if crate::demo::on() { String::new() } else { crate::update::news_for(store, user.id).unwrap_or_default() },
        version: env!("CARGO_PKG_VERSION"),

        user_initial: name
            .chars()
            .find(|c| c.is_alphanumeric())
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "·".into()),
        user_tone: tone_of(user.id),
        user_id: user.id,
        user_name: name,
        avatar: store.avatar_of(user.id).ok().flatten().unwrap_or_default(),
        is_admin: matches!(user.role, Role::Admin),

        unread: accounts.iter().map(|a| a.unread).sum(),
        snoozed: store.count_snoozed(user.id).unwrap_or(0),
        outbox: store.count_outbox(user.id).unwrap_or(0),
        drafts: store.count_drafts(user.id).unwrap_or(0),
        overdue: store.overdue_count(user.id).unwrap_or(0),
        assigned: store.assigned_count(user.id).unwrap_or(0),
        tasks_open: task_counts.0,
        tasks_late: task_counts.1 > 0,
        agents_waiting: store.agent_sends_waiting_count(user.id).unwrap_or(0),
        team: store.works_in_team(user.id).unwrap_or(false),
        assignable: store.assigns_somewhere(user.id).unwrap_or(false),

        labels: store
            .list_labels(user.id)
            .unwrap_or_default()
            .into_iter()
            .map(|l| ShellLabel {
                count: label_counts
                    .iter()
                    .find(|(id, _)| *id == l.id)
                    .map(|(_, count)| *count)
                    .unwrap_or(0),
                tone: tone_of(l.id),
                id: l.id,
                name: l.name,
            })
            .collect(),

        folders: store
            .custom_folders(user.id)
            .unwrap_or_default()
            .into_iter()
            .map(|(id, name, unseen)| ShellFolder { id, name, unseen })
            .collect(),

        searches: store
            .list_searches(user.id)
            .unwrap_or_default()
            .into_iter()
            .map(|s| ShellSearch { id: s.id, name: s.name, query: s.query })
            .collect(),

        accounts,
    }
}

fn domain_of(email: &str) -> String {
    email.rsplit_once('@').map(|(_, domain)| domain.to_lowercase()).unwrap_or_default()
}

/// A mailbox's short name; see `ShellAccount::short`.
///
/// A domain fits only while it is the only one: two mailboxes of one domain
/// (`info@` and `sales@`) cannot be told apart by domain, so they keep the whole address.
fn short_name(label: &str, email: &str, domains: &[String]) -> String {
    if !label.trim().is_empty() && !label.eq_ignore_ascii_case(email) {
        return label.to_string();
    }

    let domain = domain_of(email);
    let twins = domains.iter().filter(|d| **d == domain).count();
    if domain.is_empty() || twins > 1 {
        email.to_string()
    } else {
        domain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_name_prefers_own_label_then_domain() {
        let domains = vec!["fornax.org".to_string(), "oilco.org".to_string(), "oilco.org".to_string()];

        // One's own name, as is.
        assert_eq!(short_name("Work", "derek@fornax.org", &domains), "Work");
        // No name was given: the domain.
        assert_eq!(short_name("derek@fornax.org", "derek@fornax.org", &domains), "fornax.org");
        // The domain is not the only one: the whole address, otherwise the mailboxes cannot be told apart.
        assert_eq!(short_name("info@oilco.org", "info@oilco.org", &domains), "info@oilco.org");
        assert_eq!(short_name("", "sales@oilco.org", &domains), "sales@oilco.org");
    }

    #[test]
    fn the_undo_time_is_taken_only_from_the_list() {
        use axum_extra::extract::cookie::Cookie;

        let look_of = |value: &str| look(&CookieJar::new().add(Cookie::new(GRACE_COOKIE, value.to_string())));

        assert_eq!(look(&CookieJar::new()).grace_secs(), GRACE_DEFAULT);
        assert_eq!(look_of("30").grace_secs(), 30);
        assert_eq!(look_of("5").grace_secs(), 5);
        // A foreign value is no reason to hold an email for a day or not hold it at all.
        assert_eq!(look_of("0").grace_secs(), GRACE_DEFAULT);
        assert_eq!(look_of("86400").grace_secs(), GRACE_DEFAULT);
        assert_eq!(look_of("-5").grace_secs(), GRACE_DEFAULT);

        // And the line position too: only a known one.
        let jar = CookieJar::new().add(Cookie::new(CORNER_COOKIE, "middle"));
        assert_eq!(look(&jar).corner, "bottom-right");
        let jar = CookieJar::new().add(Cookie::new(CORNER_COOKIE, "top-left"));
        assert_eq!(look(&jar).corner, "top-left");
    }

    #[test]
    fn tone_stays_in_palette_and_is_stable() {
        for id in [1, 2, 8, 9, 16, 17, 1000] {
            let tone = tone_of(id);
            assert!((1..=TONES).contains(&tone), "tone {tone} outside the palette");
            assert_eq!(tone, tone_of(id), "the tone of one record must not change");
        }
        // Neighbouring records differ in tone.
        assert_ne!(tone_of(1), tone_of(2));
        // The ninth record closes the circle.
        assert_eq!(tone_of(1), tone_of(9));
    }

    #[test]
    fn text_tone_is_stable_and_in_palette() {
        let a = tone_of_text("olga@partner.test");
        assert_eq!(a, tone_of_text("olga@partner.test"));
        assert!((1..=TONES).contains(&a));
        assert!((1..=TONES).contains(&tone_of_text("")));
    }
}
