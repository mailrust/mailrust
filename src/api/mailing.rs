// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Mailings: the lists and issues screen, and everything a subscriber sees:
//! the subscribe form, confirmation, the email's counters, its images.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use chrono::TimeZone;
use serde::Deserialize;

use super::{AppState, LangQuery, asset_version, current_user, page_context, render_error, resolve_locale, urlencode};
use crate::mailing::{self, Block, Segment};
use crate::store::mailing::{Imported, Issue, IssueEdit, List, ListEdit, NewSubscriber, Subscriber};
use crate::store::users::{Account, User};
use crate::when::Local;

/// How many subscribers per list page.
const PAGE: i64 = 50;

/// How many addresses we take from one paste. A subscriber list is not a list of
/// campaign recipients: it is imported whole.
pub const IMPORT_MAX: usize = 50_000;

/// The limit for one email image and for all of one person's images.
pub const MEDIA_MAX: usize = 5 * 1024 * 1024;
const MEDIA_ROOM: i64 = 300 * 1024 * 1024;

// ── The list screen ─────────────────────────────────────────────────────

#[derive(Deserialize, Default)]
pub struct MailingsQuery {
    #[serde(default)]
    pub lang: Option<String>,
    /// Which list is open.
    #[serde(default, deserialize_with = "super::maybe")]
    pub list: Option<i64>,
    /// Which subscribers to show: `active`, `pending`, `gone`; empty means
    /// all.
    #[serde(default)]
    pub show: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default, deserialize_with = "super::maybe")]
    pub page: Option<i64>,
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<MailingsQuery>,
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

/// Mailboxes the person may send from: their own and those where they were given the right
/// to send.
fn boxes(state: &AppState, user: &User) -> Vec<Account> {
    state
        .store
        .list_accounts(user.id)
        .unwrap_or_default()
        .into_iter()
        .filter(|account| state.store.may_write(user.id, account.id).unwrap_or(false))
        .collect()
}

/// The address of the list's subscribe form.
fn form_url(list: &List) -> String {
    format!("{}/s/{}", crate::outreach::public_base(), list.key)
}

/// The subscribe form for embedding on one's own site, as markup. The words are in the list's
/// language: the subscriber will see it, not the owner.
fn embed_code(list: &List) -> String {
    format!(
        "<form action=\"{url}\" method=\"post\">\n  <input type=\"email\" name=\"email\" placeholder=\"{email}\" required>\n  \
         <input type=\"text\" name=\"name\" placeholder=\"{name}\">\n  \
         <input type=\"text\" name=\"website\" tabindex=\"-1\" autocomplete=\"off\" aria-hidden=\"true\" style=\"position:absolute;left:-9999px\">\n  \
         <button type=\"submit\">{button}</button>\n</form>",
        url = form_url(list),
        email = mailing::escape(&mailing::list_word(list, "join_email")),
        name = mailing::escape(&mailing::list_word(list, "join_name")),
        button = mailing::escape(&mailing::list_word(list, "join_button")),
    )
}

/// Why an issue stopped by itself, in words. The database holds a code: `bounces:4:60`,
/// `server:550 …`.
fn halt_text(why: &str, dict: &HashMap<String, String>) -> String {
    halt_words(why, dict, |kind| format!("mailing_halted_{kind}"))
}

/// The same for the email chain: the trouble is the same, the words are its own ("turn on again"
/// instead of "continue").
fn series_halt_text(why: &str, dict: &HashMap<String, String>) -> String {
    halt_words(why, dict, |kind| format!("mailing_series_halted_{kind}"))
}

/// The stop reason in words. `key` says what the word about the reason is called: an issue
/// and a chain have different words. A reason with no word for it gets no
/// words: better to keep quiet than to show a fragment.
fn halt_words(why: &str, dict: &HashMap<String, String>, key: impl Fn(&str) -> String) -> String {
    let (kind, rest) = why.split_once(':').unwrap_or((why, ""));
    let said = dict.get(&key(kind)).cloned().unwrap_or_default();
    if said.is_empty() {
        return said;
    }
    match kind {
        "bounces" | "complaints" => {
            let (bad, sent) = rest.split_once(':').unwrap_or(("?", "?"));
            said.replace("{bad}", bad).replace("{sent}", sent)
        }
        "no_box" | "business" | "mailbox" => said,
        "server" | "down" => format!("{said} {rest}").trim().to_string(),
        _ => String::new(),
    }
}

/// A share in percent, as a whole number.
fn rate(part: i64, whole: i64) -> i64 {
    if whole > 0 { (part * 100 + whole / 2) / whole } else { 0 }
}

/// When an issue left, will leave or was created, in one label.
fn issue_when(issue: &Issue, dict: &HashMap<String, String>) -> String {
    match issue.status.as_str() {
        "scheduled" => issue.send_at.map(|at| crate::when::soon(at, dict)).unwrap_or_default(),
        "draft" => crate::when::brief(issue.created_at, dict),
        _ => issue.finished_at.or(issue.started_at).map(|at| crate::when::brief(at, dict)).unwrap_or_default(),
    }
}

/// When a chain email leaves, in words: "right after subscribing", "2 days
/// after the previous one".
fn delay_text(issue: &Issue) -> String {
    let first = issue.step == 1;
    if issue.delay_hours == 0 {
        return if first { crate::i18n::word("mailing_series_now") } else { crate::i18n::word("mailing_series_at_once") };
    }
    let span = if issue.delay_hours % 24 == 0 {
        crate::i18n::count("count_days", issue.delay_hours / 24)
    } else {
        crate::i18n::count("count_hours", issue.delay_hours)
    };
    let said = if first { crate::i18n::word("mailing_series_after_join") } else { crate::i18n::word("mailing_series_after_prev") };
    said.replace("{n}", &span)
}

fn build(state: &AppState, user: &User, ctx: &super::PageContext, query: &MailingsQuery) -> anyhow::Result<String> {
    let store = &state.store;
    let lists = store.lists_of(user.id)?;
    let current = query.list.and_then(|id| lists.iter().find(|l| l.id == id)).or_else(|| lists.first()).cloned();

    let accounts = boxes(state, user);
    let show = query.show.clone().unwrap_or_default();
    let search = query.q.clone().unwrap_or_default();
    let tag = query.tag.clone().unwrap_or_default();
    let page_no = query.page.unwrap_or(1).max(1);

    let mut stats = minijinja::context! {};
    let mut issues: Vec<minijinja::Value> = Vec::new();
    let mut subscribers: Vec<minijinja::Value> = Vec::new();
    let mut tags: Vec<minijinja::Value> = Vec::new();
    let mut series = minijinja::context! {};
    let (mut found, mut pages) = (0i64, 1i64);

    if let Some(list) = &current {
        // The email chain: what a new subscriber gets and when.
        let (going, finished) = store.series_counts(list.id)?;
        let steps: Vec<minijinja::Value> = store
            .series_steps(list.id)?
            .into_iter()
            .map(|issue| {
                let counted = store.issue_stats(issue.id).unwrap_or_default();
                minijinja::context! {
                    id => issue.id,
                    step => issue.step,
                    subject => issue.subject.clone(),
                    when => delay_text(&issue),
                    sent => counted.sent,
                    open_rate => rate(counted.opened, counted.sent),
                    // An email without a subject or words will not leave: the subscriber
                    // will wait on it until it is finished.
                    ready => !issue.subject.trim().is_empty() && !mailing::is_empty(&issue),
                }
            })
            .collect();
        series = minijinja::context! {
            on => list.series,
            steps => steps,
            going => going,
            finished => finished,
            // It stopped by itself: we say why: otherwise "turned off" reads
            // as one's own decision the person forgot about.
            halted => series_halt_text(&list.series_why, &ctx.dict),
        };

        let s = store.list_stats(list.id)?;
        stats = minijinja::context! {
            active => s.active,
            pending => s.pending,
            unsubscribed => s.unsubscribed,
            bounced => s.bounced,
            complained => s.complained,
            gone => s.unsubscribed + s.bounced + s.complained,
            total => s.total(),
            joined => s.joined,
            left => s.left,
            growth => growth_line(&store.list_growth(list.id, 30)?),
        };

        issues = store
            .issues_of(list.id)?
            .into_iter()
            .map(|(issue, stats)| {
                minijinja::context! {
                    id => issue.id,
                    subject => issue.subject,
                    status => issue.status,
                    when => issue_when(&issue, &ctx.dict),
                    sent => stats.sent,
                    total => issue.total,
                    open_rate => rate(stats.opened, stats.sent),
                    click_rate => rate(stats.clicked, stats.sent),
                    counted => stats.sent > 0,
                    halted => !issue.paused_why.is_empty(),
                }
            })
            .collect();

        found = store.count_subscribers(list.id, &show, &search, &tag)?;
        pages = ((found + PAGE - 1) / PAGE).max(1);
        let page_no = page_no.min(pages);
        subscribers = store
            .list_subscribers(list.id, &show, &search, &tag, PAGE, (page_no - 1) * PAGE)?
            .into_iter()
            .map(|s| {
                minijinja::context! {
                    id => s.id,
                    email => s.email,
                    name => s.name,
                    tags => s.tags(),
                    tags_text => s.tags().join(" "),
                    status => s.status,
                    source => s.source,
                    when => crate::when::brief(s.confirmed_at.unwrap_or(s.created_at), &ctx.dict),
                    seen => s.seen_at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                    left => s.left_at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                    fields => crate::outreach::fields_text(&s.fields()),
                    can_resend => s.status == "pending" && s.confirm_count < crate::store::mailing::MAX_CONFIRMS,
                }
            })
            .collect();

    }

    // The address of this same page with another filter, for tabs and pages.
    let list_id = current.as_ref().map(|l| l.id).unwrap_or(0);
    let base = |show: &str, tag: &str| {
        let mut url = format!("/mailings?list={list_id}");
        if !show.is_empty() {
            url.push_str(&format!("&show={show}"));
        }
        if !search.is_empty() {
            url.push_str(&format!("&q={}", urlencode(&search)));
        }
        if !tag.is_empty() {
            url.push_str(&format!("&tag={}", urlencode(tag)));
        }
        url
    };
    let page_no = page_no.min(pages);

    // Tags filter in one click: a click on the chosen one removes the filter.
    if let Some(list) = &current {
        let chosen = tag.trim().trim_start_matches('#').to_lowercase();
        tags = store
            .list_tags(list.id, 12)?
            .into_iter()
            .map(|(name, count)| {
                let on = name == chosen;
                minijinja::context! {
                    url => if on { base(&show, "") } else { base(&show, &name) },
                    on => on,
                    name => name,
                    count => count,
                }
            })
            .collect();
    }

    let template = state.templates.get_template("mailings.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "mailings"),
        failed => query.failed.clone().unwrap_or_default(),
        saved => query.saved.clone().unwrap_or_default(),

        lists => lists.iter().map(|l| minijinja::context! {
            id => l.id,
            name => l.name.clone(),
            current => l.id == list_id,
        }).collect::<Vec<_>>(),
        list => current.as_ref().map(|l| minijinja::context! {
            id => l.id,
            name => l.name.clone(),
            account_id => l.account_id.unwrap_or(0),
            // The list's mailbox was deleted or the person lost the right to send from it.
            no_box => !l.account_id.is_some_and(|id| accounts.iter().any(|a| a.id == id)),
            from_name => l.from_name.clone(),
            reply_to => l.reply_to.clone(),
            footer => l.footer.clone(),
            confirm => l.confirm,
            open => l.open,
            lang => l.lang.clone(),
            accent => l.accent.clone(),
            logo_url => l.logo_url.clone(),
            after_url => l.after_url.clone(),
            form_url => form_url(l),
            embed => embed_code(l),
        }),
        accounts => accounts.iter().map(|a| minijinja::context! {
            id => a.id,
            label => a.email.clone(),
            tone => super::shell::tone_of(a.id),
        }).collect::<Vec<_>>(),
        langs => ctx.locales.iter().map(|(code, name)| minijinja::context! { value => *code, label => name.clone() }).collect::<Vec<_>>(),
        stats => stats,
        issues => issues,
        series => series,
        subscribers => subscribers,
        tags => tags,
        found => found,
        show => show.clone(),
        search => search.clone(),
        tag => tag.clone(),
        show_urls => minijinja::context! {
            all => base("", &tag),
            active => base("active", &tag),
            pending => base("pending", &tag),
            gone => base("gone", &tag),
        },
        page => page_no,
        pages => pages,
        has_prev => page_no > 1,
        has_next => page_no < pages,
        pager_base => format!("{}&", base(&show, &tag)),
    })?)
}

/// Where to return after an action: the same list, the right place on the page.
fn back(list: i64, anchor: &str, note: &str, text: &str) -> Response {
    let mut url = format!("/mailings?list={list}");
    if !text.is_empty() {
        url.push_str(&format!("&{note}={}", urlencode(text)));
    }
    if !anchor.is_empty() {
        url.push_str(&format!("#{anchor}"));
    }
    Redirect::to(&url).into_response()
}

// ── List ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ListForm {
    pub action: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub account_id: i64,
    #[serde(default)]
    pub from_name: String,
    #[serde(default)]
    pub reply_to: String,
    #[serde(default)]
    pub footer: String,
    #[serde(default)]
    pub confirm: Option<String>,
    #[serde(default)]
    pub open: Option<String>,
    #[serde(default)]
    pub lang: String,
    #[serde(default)]
    pub accent: String,
    #[serde(default)]
    pub logo_url: String,
    #[serde(default)]
    pub after_url: String,
}

/// A page or image address from the settings: empty or a real address.
/// Nothing else gets into an email or a redirect.
fn web_address(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Some(String::new());
    }
    let lower = raw.to_lowercase();
    ((lower.starts_with("https://") || lower.starts_with("http://")) && !raw.contains(char::is_whitespace) && raw.len() <= 500)
        .then(|| raw.to_string())
}

pub async fn list_action(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::Form(form): axum::Form<ListForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let store = &state.store;
    let may = |account: i64| account > 0 && store.may_write(user.id, account).unwrap_or(false);

    match form.action.as_str() {
        "create" => {
            // The mailbox is the named one or the one the person usually writes from.
            let account = if may(form.account_id) {
                Some(form.account_id)
            } else {
                store.default_account(user.id).ok().flatten().filter(|id| may(*id)).or_else(|| boxes(&state, &user).first().map(|a| a.id))
            };
            let locale = resolve_locale(&jar, &headers, &LangQuery::default());
            match store.create_list(user.id, &form.name, account, locale) {
                Ok(id) => back(id, "", "saved", &crate::i18n::word("mailing_list_created")),
                Err(e) => back(form.id, "", "failed", &super::explain(&e)),
            }
        }
        "save" => {
            let Ok(Some(list)) = store.list_of(user.id, form.id) else {
                return back(0, "", "", "");
            };
            let fail = |text: String| back(list.id, "settings", "failed", &text);

            let reply_to = form.reply_to.trim();
            if !reply_to.is_empty() && crate::store::mailing::clean_email(reply_to).is_none() {
                return fail(crate::i18n::word("told_bad_address"));
            }
            let accent = form.accent.trim();
            let hex = accent.strip_prefix('#').unwrap_or("");
            if !accent.is_empty() && !((hex.len() == 6 || hex.len() == 3) && hex.chars().all(|c| c.is_ascii_hexdigit())) {
                return fail(crate::i18n::word("told_list_accent"));
            }
            let (Some(logo_url), Some(after_url)) = (web_address(&form.logo_url), web_address(&form.after_url)) else {
                return fail(crate::i18n::word("told_list_address"));
            };

            let edit = ListEdit {
                name: form.name.clone(),
                // Someone else's mailbox cannot be put into one's own list; an unclear one means
                // the previous one.
                account_id: if may(form.account_id) { Some(form.account_id) } else { list.account_id },
                from_name: form.from_name.clone(),
                reply_to: reply_to.to_string(),
                footer: form.footer.clone(),
                confirm: form.confirm.is_some(),
                lang: form.lang.clone(),
                open: form.open.is_some(),
                accent: accent.to_string(),
                logo_url,
                after_url,
            };
            match store.update_list(user.id, list.id, &edit) {
                Ok(()) => back(list.id, "settings", "saved", &crate::i18n::word("mailing_saved")),
                Err(e) => back(list.id, "settings", "failed", &super::explain(&e)),
            }
        }
        "delete" => {
            if let Err(e) = store.delete_list(user.id, form.id) {
                tracing::warn!("list {} not deleted: {e:#}", form.id);
            }
            back(0, "", "", "")
        }
        "series_on" | "series_off" => {
            if let Err(e) = store.set_series(user.id, form.id, form.action == "series_on") {
                tracing::warn!("series of list {} not toggled: {e:#}", form.id);
            }
            back(form.id, "series", "", "")
        }
        other => {
            tracing::warn!("unknown list action: {other}");
            back(form.id, "", "", "")
        }
    }
}

// ── Subscribers ─────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct SubscriberForm {
    pub action: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub list_id: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub id: i64,
    /// A pasted list, for import.
    #[serde(default)]
    pub list: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tags: String,
    #[serde(default)]
    pub fields: String,
    /// Import: start the list's email chain for those added.
    #[serde(default)]
    pub series: Option<String>,
}

/// Table columns that mean "tags" rather than a custom field.
const TAG_COLUMNS: [&str; 5] = ["tags", "tag", "метки", "метка", "теги"];

/// The import result in words: how many were added and what did not get in.
fn import_text(counts: &[(usize, String)]) -> String {
    counts
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{what} {count}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

pub async fn subscriber_action(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<SubscriberForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let store = &state.store;

    if form.action == "import" {
        let Ok(Some(list)) = store.list_of(user.id, form.list_id) else {
            return back(0, "", "", "");
        };
        let (people, unreadable) = crate::outreach::read_people(&form.list, IMPORT_MAX);
        if people.is_empty() {
            return back(list.id, "subscribers", "failed", &crate::i18n::word("mailing_import_empty"));
        }
        let extra = mailing::tags_of(&form.tags);
        let store = store.clone();
        let list_id = list.id;
        let list_owner = list.user_id;
        let list_name = format!("import · {}", list.name);
        let greet = form.series.is_some();

        // An import is thousands of records in a row: its place is in a thread for long
        // work, not among the request handlers.
        let counted = tokio::task::spawn_blocking(move || {
            let (mut added, mut updated, mut same, mut gone, mut stopped, mut bad) = (0usize, 0usize, 0usize, 0usize, 0usize, unreadable);
            let mut left = 0usize;
            for person in people {
                if person.email.is_empty() {
                    bad += 1;
                    continue;
                }
                let mut fields = person.vars;
                // A file from another service says who left or bounced there: they go to
                // the stop list, not into the list, so moving never writes to them again.
                let reason = match mailing::moved_status(&mut fields) {
                    mailing::Moved::Keep => None,
                    mailing::Moved::Left => Some("unsubscribed"),
                    mailing::Moved::Bounced => Some("bounced"),
                };
                if let Some(reason) = reason {
                    match store.suppress(list_owner, &person.email, reason, &list_name) {
                        Ok(_) => left += 1,
                        Err(_) => bad += 1,
                    }
                    continue;
                }
                let mut tags = extra.clone();
                for column in TAG_COLUMNS {
                    let key = fields.keys().find(|key| key.to_lowercase() == column).cloned();
                    if let Some(value) = key.and_then(|key| fields.remove(&key)) {
                        for tag in mailing::tags_of(value.as_str().unwrap_or_default()) {
                            if !tags.contains(&tag) {
                                tags.push(tag);
                            }
                        }
                    }
                }
                let new = NewSubscriber { email: person.email, name: person.name, fields, tags, ip: String::new() };
                match store.import_subscriber(&list, &new, "import") {
                    Ok(Imported::New(id)) => {
                        added += 1;
                        // The chain only for those added now, and
                        // only on the owner's word: old acquaintances
                        // need no "welcome".
                        if greet {
                            if let Err(e) = mailing::start_series(&store, &list, id) {
                                tracing::warn!("series for imported subscriber not started: {e:#}");
                            }
                        }
                    }
                    Ok(Imported::Updated(_)) => updated += 1,
                    Ok(Imported::Same(_)) => same += 1,
                    Ok(Imported::Gone) => gone += 1,
                    Ok(Imported::Stopped) => stopped += 1,
                    Ok(Imported::Bad) => bad += 1,
                    Err(e) => {
                        tracing::warn!("subscriber not imported: {e:#}");
                        bad += 1;
                    }
                }
            }
            (added, updated, same, gone, stopped, bad, left)
        })
        .await;

        return match counted {
            Ok((added, updated, same, gone, stopped, bad, left)) => {
                let text = import_text(&[
                    (added, crate::i18n::word("mailing_import_added")),
                    (left, crate::i18n::word("mailing_import_left")),
                    (updated, crate::i18n::word("mailing_import_updated")),
                    (same, crate::i18n::word("mailing_import_same")),
                    (gone, crate::i18n::word("mailing_import_gone")),
                    (stopped, crate::i18n::word("mailing_import_stopped")),
                    (bad, crate::i18n::word("mailing_import_bad")),
                ]);
                back(list_id, "subscribers", if added + updated + same > 0 { "saved" } else { "failed" }, &text)
            }
            Err(e) => {
                tracing::error!("subscriber import aborted: {e:#}");
                back(list_id, "subscribers", "failed", &crate::i18n::word("mailing_import_empty"))
            }
        };
    }

    // Everything else is about one subscriber, and they must be from their own
    // list: the ids go in a row, and someone else's could otherwise be edited at random.
    let Ok(Some(subscriber)) = store.subscriber_of(user.id, form.id) else {
        return back(form.list_id, "subscribers", "", "");
    };
    let list_id = subscriber.list_id;

    let done = match form.action.as_str() {
        "edit" => store
            .edit_subscriber(subscriber.id, &form.name, &crate::outreach::read_fields(&form.fields), &mailing::tags_of(&form.tags))
            .map(|()| {
                mailing::subscriber_changed(store, subscriber.id);
                crate::i18n::word("mailing_saved")
            }),
        "retire" => store.retire_subscriber(subscriber.id).map(|()| {
            mailing::tell_hooks(store, subscriber.id, "subscriber.unsubscribed");
            crate::i18n::word("mailing_retired")
        }),
        "delete" => store.delete_subscriber(subscriber.id).map(|()| String::new()),
        "resend" => match store.mailing_list(list_id) {
            Ok(Some(list)) => match mailing::send_confirmation(store, &list, &subscriber) {
                Ok(true) => Ok(crate::i18n::word("mailing_confirm_resent")),
                Ok(false) => return back(list_id, "subscribers", "failed", &crate::i18n::word("mailing_confirm_wait")),
                Err(e) => Err(e),
            },
            _ => Ok(String::new()),
        },
        other => {
            tracing::warn!("unknown subscriber action: {other}");
            Ok(String::new())
        }
    };

    match done {
        Ok(text) => back(list_id, "subscribers", "saved", &text),
        Err(e) => back(list_id, "subscribers", "failed", &super::explain(&e)),
    }
}

/// The list export as a table: address, name, state, tags, dates and custom
/// fields as columns.
pub async fn export(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Query(query): axum::extract::Query<MailingsQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(Some(list)) = state.store.list_of(user.id, query.list.unwrap_or(0)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(people) = state.store.all_subscribers(list.id) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let mut own: Vec<String> = Vec::new();
    for person in &people {
        for key in person.fields().keys() {
            if !own.contains(key) {
                own.push(key.clone());
            }
        }
    }

    let cell = |text: &str| {
        // Excel would execute a value starting with a formula sign as
        // a formula. Foreign data must not execute: we put an apostrophe.
        let text = if text.starts_with(['=', '+', '-', '@']) { format!("'{text}") } else { text.to_string() };
        if text.contains([',', '"', '\n', '\r']) { format!("\"{}\"", text.replace('"', "\"\"")) } else { text }
    };
    let day = |at: Option<i64>| at.map(crate::when::stamp).unwrap_or_default();

    let mut head: Vec<String> =
        ["email", "name", "status", "tags", "subscribed", "confirmed", "left", "source"].iter().map(|name| name.to_string()).collect();
    head.extend(own.iter().map(|key| cell(key)));

    let mut out = String::from("\u{feff}");
    out.push_str(&head.join(","));
    out.push_str("\r\n");
    for person in &people {
        let fields = person.fields();
        let mut row = vec![
            cell(&person.email),
            cell(&person.name),
            cell(&person.status),
            cell(&person.tags().join(" ")),
            day(Some(person.created_at)),
            day(person.confirmed_at),
            day(person.left_at),
            cell(&person.source),
        ];
        for key in &own {
            row.push(cell(&match fields.get(key) {
                Some(serde_json::Value::String(text)) => text.clone(),
                Some(serde_json::Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            }));
        }
        out.push_str(&row.join(","));
        out.push_str("\r\n");
    }

    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"list-{}.csv\"", list.id)),
        ],
        out,
    )
        .into_response()
}

// ── Issue ───────────────────────────────────────────────────────────────

#[derive(Deserialize, Default)]
pub struct IssueQuery {
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default, deserialize_with = "super::maybe")]
    pub id: Option<i64>,
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct IssueForm {
    #[serde(default)]
    pub action: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub id: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub list_id: i64,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub preheader: String,
    #[serde(default)]
    pub mode: String,
    /// The email blocks, as JSON: the editor on the page builds it.
    #[serde(default)]
    pub blocks: String,
    /// A few words for the assistant to lay the email out from.
    #[serde(default)]
    pub brief: String,
    #[serde(default)]
    pub html: String,
    #[serde(default)]
    pub tags: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub active_days: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub quiet_days: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub per_hour: i64,
    #[serde(default)]
    pub track_opens: Option<String>,
    #[serde(default)]
    pub track_clicks: Option<String>,
    #[serde(default)]
    pub send_at: String,
    /// A chain email: how many hours after the previous one.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub delay_hours: i64,
}

/// How many characters we take from one block field and from one's own markup.
const BLOCK_TEXT_MAX: usize = 20_000;
const HTML_MAX: usize = 512 * 1024;

/// Blocks from the form, in the form they will go into the database: no more than
/// the allowed number and length, without empty ones.
pub(crate) fn clean_blocks(raw: &str) -> Vec<Block> {
    let cut = |text: &str| text.chars().take(BLOCK_TEXT_MAX).collect::<String>();
    mailing::blocks_of(raw)
        .into_iter()
        .take(mailing::MAX_BLOCKS)
        .map(|block| match block {
            Block::Heading { text } => Block::Heading { text: cut(text.trim()) },
            Block::Text { text } => Block::Text { text: cut(text.trim_end()) },
            Block::Image { url, alt, link } => Block::Image { url: cut(url.trim()), alt: cut(alt.trim()), link: cut(link.trim()) },
            Block::Button { text, url } => Block::Button { text: cut(text.trim()), url: cut(url.trim()) },
            Block::Divider => Block::Divider,
            Block::Quote { text, by } => Block::Quote { text: cut(text.trim_end()), by: cut(by.trim()) },
            Block::Columns { left, right } => Block::Columns { left: cut(left.trim_end()), right: cut(right.trim_end()) },
            Block::Card { url, title, text, link } => {
                Block::Card { url: cut(url.trim()), title: cut(title.trim()), text: cut(text.trim_end()), link: cut(link.trim()) }
            }
            Block::Social { text } => Block::Social { text: cut(text.trim()) },
        })
        .collect()
}

/// What was typed in the issue form, as an edit for the database.
fn edit_of(form: &IssueForm) -> IssueEdit {
    let segment = Segment {
        tags: mailing::tags_of(&form.tags),
        active_days: form.active_days.clamp(0, 3650),
        quiet_days: form.quiet_days.clamp(0, 3650),
    };
    let html = if form.html.len() > HTML_MAX {
        let mut end = HTML_MAX;
        while !form.html.is_char_boundary(end) {
            end -= 1;
        }
        form.html[..end].to_string()
    } else {
        form.html.clone()
    };
    IssueEdit {
        subject: form.subject.chars().take(300).collect(),
        preheader: form.preheader.chars().take(300).collect(),
        blocks: serde_json::to_string(&clean_blocks(&form.blocks)).unwrap_or_else(|_| "[]".into()),
        html,
        mode: if form.mode == "html" { "html".into() } else { "blocks".into() },
        segment: serde_json::to_string(&segment).unwrap_or_else(|_| "{}".into()),
        per_hour: if form.per_hour > 0 { form.per_hour } else { 300 },
        track_opens: form.track_opens.is_some(),
        track_clicks: form.track_clicks.is_some(),
        delay_hours: form.delay_hours,
    }
}

/// The issue as it would become if what was typed were saved, for the preview.
fn typed_issue(saved: &Issue, form: &IssueForm) -> Issue {
    let edit = edit_of(form);
    Issue {
        subject: edit.subject.trim().to_string(),
        preheader: edit.preheader.trim().to_string(),
        blocks: edit.blocks,
        html: edit.html,
        mode: edit.mode,
        segment: edit.segment,
        per_hour: edit.per_hour,
        track_opens: edit.track_opens,
        track_clicks: edit.track_clicks,
        ..saved.clone()
    }
}

/// Whom to show the email to in the preview: the first subscribed one, and while
/// the list is empty, a made-up one with the mailbox's own address.
fn sample_reader(state: &AppState, list: &List, account: Option<&Account>) -> Subscriber {
    if let Ok(mut found) = state.store.list_subscribers(list.id, "active", "", "", 1, 0) {
        if let Some(first) = found.pop() {
            return first;
        }
    }
    Subscriber {
        id: 0,
        list_id: list.id,
        email: account.map(|a| a.email.clone()).unwrap_or_else(|| "reader@example.com".into()),
        name: account.map(|a| a.label.clone()).unwrap_or_default(),
        fields: "{}".into(),
        tags: " ".into(),
        status: "active".into(),
        source: "manual".into(),
        token: String::new(),
        soft_bounces: 0,
        created_at: 0,
        confirmed_at: None,
        left_at: None,
        seen_at: None,
        confirm_sent_at: None,
        confirm_count: 0,
    }
}

fn list_account(state: &AppState, user: &User, list: &List) -> Option<Account> {
    let id = list.account_id?;
    boxes(state, user).into_iter().find(|account| account.id == id)
}

/// Which address the list's email links will go through: the own address of its
/// mailbox's domain or the client's shared address. The preview and the test email must
/// show the same as what goes to the subscriber.
fn link_base(state: &AppState, account: Option<&Account>) -> String {
    match account {
        Some(account) => crate::links::base_for(&state.store, &account.email),
        None => crate::outreach::public_base(),
    }
}

pub async fn issue_page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<IssueQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: query.lang.clone() });
    let ctx = page_context(locale, &jar);

    let Ok(Some(issue)) = state.store.issue_of(user.id, query.id.unwrap_or(0)) else {
        return Redirect::to("/mailings").into_response();
    };
    match build_issue(&state, &user, &ctx, &issue, &query) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

fn build_issue(state: &AppState, user: &User, ctx: &super::PageContext, issue: &Issue, query: &IssueQuery) -> anyhow::Result<String> {
    let store = &state.store;
    let list = store.list_of(user.id, issue.list_id)?.ok_or_else(|| anyhow::anyhow!("the issue has no list"))?;
    let account = list_account(state, user, &list);
    let segment = issue.segment();
    let stats = store.issue_stats(issue.id)?;

    // The email as the subscriber will get it is always shown: for
    // a draft it is the preview, for a sent one a record of what went out.
    let draft = mailing::draft_of(issue, &list);
    let reader = sample_reader(state, &list, account.as_ref());
    let letter = mailing::letter_for(issue, &draft, &reader, None, &link_base(state, account.as_ref()));

    let blocks: Vec<minijinja::Value> = mailing::blocks_of(&issue.blocks)
        .into_iter()
        // A block goes to the page as it is stored: its kind and its fields.
        .map(|block| minijinja::Value::from_serialize(&block))
        .collect();

    let links: Vec<minijinja::Value> = store
        .link_stats(issue.id)?
        .into_iter()
        .map(|link| minijinja::context! { url => link.url, people => link.people, clicks => link.clicks, rate => rate(link.people, stats.sent) })
        .collect();
    let failures: Vec<minijinja::Value> = store
        .issue_failures(issue.id, 20)?
        .into_iter()
        .map(|(to, said)| {
            let said = match said.as_str() {
                "suppressed" => crate::i18n::word("mailing_failed_suppressed"),
                "hard" | "blocked" | "soft" => crate::i18n::word(&format!("mailing_bounce_{said}")),
                _ => said,
            };
            minijinja::context! { to => to, said => said }
        })
        .collect();

    let template = state.templates.get_template("issue.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "mailings"),
        failed => query.failed.clone().unwrap_or_default(),
        saved => query.saved.clone().unwrap_or_default(),

        list => minijinja::context! {
            id => list.id,
            name => list.name.clone(),
            no_box => account.is_none(),
            from => account.as_ref().map(|a| a.email.clone()).unwrap_or_default(),
            series => list.series,
        },
        issue => minijinja::context! {
            id => issue.id,
            subject => issue.subject.clone(),
            preheader => issue.preheader.clone(),
            mode => if issue.mode == "html" { "html" } else { "blocks" },
            blocks => issue.blocks.clone(),
            html => issue.html.clone(),
            status => issue.status.clone(),
            editable => issue.editable(),
            per_hour => issue.per_hour,
            track_opens => issue.track_opens,
            track_clicks => issue.track_clicks,
            tags => segment.tags.join(" "),
            active_days => if segment.active_days > 0 { segment.active_days.to_string() } else { String::new() },
            quiet_days => if segment.quiet_days > 0 { segment.quiet_days.to_string() } else { String::new() },
            narrowed => segment != Segment::default(),
            total => issue.total,
            when => issue_when(issue, &ctx.dict),
            halted => halt_text(&issue.paused_why, &ctx.dict),
            // A chain email: its place, its delay, and whether it is the last:
            // only the last one can be removed.
            step => issue.step,
            delay_hours => issue.delay_hours,
            delay_text => if issue.in_series() { delay_text(issue) } else { String::new() },
            last_step => issue.in_series() && store.series_steps(list.id)?.last().is_some_and(|last| last.id == issue.id),
        },
        blocks => blocks,
        tags => store.list_tags(list.id, 12)?.into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
        audience => store.audience(list.id, &segment)?,
        stats => minijinja::context! {
            queued => stats.queued,
            sent => stats.sent,
            failed => stats.failed,
            bounced => stats.bounced,
            opened => stats.opened,
            clicked => stats.clicked,
            left => stats.left,
            complained => stats.complained,
            open_rate => rate(stats.opened, stats.sent),
            click_rate => rate(stats.clicked, stats.sent),
            progress => rate(stats.sent + stats.failed, issue.total.max(stats.queued)),
        },
        links => links,
        failures => failures,
        preview => minijinja::context! {
            subject => letter.subject,
            html => letter.html,
            to => reader.email,
        },
    })?)
}

fn back_to_issue(id: i64, note: &str, text: &str) -> Response {
    let mut url = format!("/mailings/issue?id={id}");
    if !text.is_empty() {
        url.push_str(&format!("&{note}={}", urlencode(text)));
    }
    Redirect::to(&url).into_response()
}

/// The time from the "when to send" field, by the person's clock. The past does not
/// fit: an issue scheduled for yesterday would leave at once.
fn parse_when(raw: &str) -> Option<i64> {
    let naive = chrono::NaiveDateTime::parse_from_str(raw.trim(), "%Y-%m-%dT%H:%M").ok()?;
    let at = Local.from_local_datetime(&naive).single()?.timestamp();
    (at > chrono::Utc::now().timestamp()).then_some(at)
}

/// What an issue lacks to leave. `None` means everything is in place.
fn not_ready(state: &AppState, user: &User, issue: &Issue, list: &List) -> Option<String> {
    if list_account(state, user, list).is_none() {
        return Some(crate::i18n::word("mailing_need_box"));
    }
    if issue.subject.trim().is_empty() {
        return Some(crate::i18n::word("mailing_need_subject"));
    }
    if mailing::is_empty(issue) {
        return Some(crate::i18n::word("mailing_need_body"));
    }
    if state.store.audience(list.id, &issue.segment()).unwrap_or(0) == 0 {
        return Some(crate::i18n::word("mailing_need_people"));
    }
    None
}

pub async fn issue_action(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<IssueForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let store = &state.store;

    if matches!(form.action.as_str(), "create" | "step") {
        let Ok(Some(list)) = store.list_of(user.id, form.list_id) else {
            return back(0, "", "", "");
        };
        // `step` is not an issue but a chain email: it goes to the end of the chain.
        let made = if form.action == "step" { store.add_series_step(list.id) } else { store.create_issue(list.id) };
        return match made {
            Ok(id) => back_to_issue(id, "", ""),
            Err(e) => back(list.id, if form.action == "step" { "series" } else { "issues" }, "failed", &super::explain(&e)),
        };
    }

    let Ok(Some(issue)) = store.issue_of(user.id, form.id) else {
        return back(form.list_id, "issues", "", "");
    };
    let Ok(Some(list)) = store.list_of(user.id, issue.list_id) else {
        return back(0, "", "", "");
    };
    let issue_id = issue.id;
    let fail = |text: String| back_to_issue(issue_id, "failed", &text);

    // Actions from the email form first save what was typed: sending or
    // sending oneself the old text while the new one is already on screen is a deception.
    // A ready layout or the assistant's one replaces the blocks: that is also an
    // edit from the form, saved together with the rest of what was typed.
    let starter = form.action.strip_prefix("template:");
    let from_editor = matches!(form.action.as_str(), "save" | "test" | "send" | "schedule" | "assemble") || starter.is_some();
    if from_editor {
        if !issue.editable() {
            return fail(crate::i18n::word("mailing_locked"));
        }
        let mut edit = edit_of(&form);
        if let Some(name) = starter {
            let Some(blocks) = mailing::starter(name) else {
                return fail(crate::i18n::word("mailing_start_unknown"));
            };
            edit.blocks = serde_json::to_string(&blocks).unwrap_or_else(|_| "[]".into());
            edit.mode = "blocks".into();
        }
        if form.action == "assemble" {
            let made = match super::assist::access(&state, &user) {
                Ok(access) => crate::assist::assemble(&access, &form.brief).await,
                Err(e) => Err(e),
            };
            // Whatever went wrong, what the person typed is kept: only the blocks wait.
            let blocks = match &made {
                Ok(made) => clean_blocks(&serde_json::Value::Array(made.blocks.clone()).to_string()),
                Err(_) => Vec::new(),
            };
            let made = match made {
                Ok(made) if !blocks.is_empty() => made,
                failed => {
                    let _ = store.save_issue(issue.id, &edit);
                    let why = match failed {
                        Err(e) => super::explain(&e),
                        Ok(_) => crate::i18n::word("told_assemble_failed"),
                    };
                    return fail(why);
                }
            };
            edit.blocks = serde_json::to_string(&blocks).unwrap_or_else(|_| "[]".into());
            edit.mode = "blocks".into();
            // What the person already wrote in the subject stays theirs.
            if edit.subject.trim().is_empty() {
                edit.subject = made.subject;
            }
            if edit.preheader.trim().is_empty() {
                edit.preheader = made.preheader;
            }
        }
        // A chain email's pace is its own, and a request without it (another page,
        // someone else's program) does not reset it to the issue's pace.
        if issue.in_series() && form.per_hour <= 0 {
            edit.per_hour = issue.per_hour;
        }
        if let Err(e) = store.save_issue(issue.id, &edit) {
            return back_to_issue(issue.id, "failed", &super::explain(&e));
        }
    }
    let issue = match store.issue(issue.id) {
        Ok(Some(fresh)) => fresh,
        _ => issue,
    };

    match form.action.as_str() {
        "save" => back_to_issue(issue.id, "saved", &crate::i18n::word("mailing_saved")),
        "assemble" => back_to_issue(issue.id, "saved", &crate::i18n::word("mailing_assembled")),
        _ if starter.is_some() => back_to_issue(issue.id, "saved", &crate::i18n::word("mailing_layout_ready")),
        "test" => match send_test(&state, &user, &issue, &list) {
            Ok(to) => back_to_issue(issue.id, "saved", &format!("{} {to}", crate::i18n::word("mailing_test_sent"))),
            Err(e) => back_to_issue(issue.id, "failed", &super::explain(&e)),
        },
        "send" | "schedule" => {
            if let Some(text) = not_ready(&state, &user, &issue, &list) {
                return fail(text);
            }
            let send_at = if form.action == "schedule" {
                match parse_when(&form.send_at) {
                    Some(at) => Some(at),
                    None => return fail(crate::i18n::word("mailing_need_when")),
                }
            } else {
                None
            };
            match store.schedule_issue(issue.id, send_at) {
                Ok(true) => {
                    let people = store.audience(list.id, &issue.segment()).unwrap_or(0);
                    crate::audit::note(store, Some(&user), "issue_sent", &list.name, &format!("{} · {people}", issue.subject));
                    let said = if send_at.is_some() { crate::i18n::word("mailing_scheduled") } else { crate::i18n::word("mailing_started") };
                    back_to_issue(issue.id, "saved", &format!("{said} {people}"))
                }
                Ok(false) => fail(crate::i18n::word("mailing_locked")),
                Err(e) => back_to_issue(issue.id, "failed", &super::explain(&e)),
            }
        }
        "unschedule" => {
            store.unschedule_issue(issue.id).ok();
            back_to_issue(issue.id, "", "")
        }
        "pause" => {
            store.pause_issue(issue.id, "").ok();
            back_to_issue(issue.id, "", "")
        }
        "resume" => {
            // The stop reason must be fixed first: without a mailbox the issue
            // would stop again right away.
            if list_account(&state, &user, &list).is_none() {
                return fail(crate::i18n::word("mailing_need_box"));
            }
            store.resume_issue(issue.id).ok();
            back_to_issue(issue.id, "", "")
        }
        "copy" => match store.copy_issue(issue.id) {
            Ok(copy) => back_to_issue(copy, "saved", &crate::i18n::word("mailing_issue_copied")),
            Err(e) => back_to_issue(issue.id, "failed", &super::explain(&e)),
        },
        "delete" => match store.delete_issue(issue.id) {
            Ok(true) => back(list.id, "issues", "", ""),
            _ => fail(crate::i18n::word("mailing_delete_running")),
        },
        "drop_step" => match store.drop_series_step(issue.id) {
            Ok(true) => back(list.id, "series", "", ""),
            _ => fail(crate::i18n::word("mailing_step_locked")),
        },
        other => {
            tracing::warn!("unknown issue action: {other}");
            back_to_issue(issue.id, "", "")
        }
    }
}

/// A test email to oneself: the same email that goes to subscribers, into one's own
/// mailbox, to see how it looks in mail, not in a preview box. It has no
/// counters, and the unsubscribe link leads to a demonstration page.
fn send_test(state: &AppState, user: &User, issue: &Issue, list: &List) -> anyhow::Result<String> {
    let account = list_account(state, user, list).ok_or_else(|| anyhow::Error::new(crate::i18n::told("mailing_need_box")))?;
    anyhow::ensure!(!issue.subject.trim().is_empty(), crate::i18n::told("mailing_need_subject"));

    let draft = mailing::draft_of(issue, list);
    let mut reader = sample_reader(state, list, Some(&account));
    reader.email = account.email.clone();
    let prepared = mailing::prepare(issue, list, &account, &draft, &reader, None, &link_base(state, Some(&account)))?;

    let queued = state.store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: user.id,
        account_id: account.id,
        subject: issue.subject.clone(),
        recipients: prepared.recipients.clone(),
        raw: prepared.raw,
        message_id: prepared.message_id,
        send_at: chrono::Utc::now().timestamp(),
    })?;
    // The email was not written by the editor: undo simply takes it off sending.
    state.store.set_mail_kind(queued, "auto")?;
    Ok(account.email)
}

/// A preview of what is typed in the form right now, before saving.
pub async fn preview(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<IssueForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(Some(saved)) = state.store.issue_of(user.id, form.id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(Some(list)) = state.store.list_of(user.id, saved.list_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let issue = typed_issue(&saved, &form);
    let account = list_account(&state, &user, &list);
    let reader = sample_reader(&state, &list, account.as_ref());
    let draft = mailing::draft_of(&issue, &list);
    let letter = mailing::letter_for(&issue, &draft, &reader, None, &link_base(&state, account.as_ref()));

    axum::Json(serde_json::json!({
        "subject": letter.subject,
        "html": letter.html,
        "to": reader.email,
        "audience": state.store.audience(list.id, &issue.segment()).unwrap_or(0),
    }))
    .into_response()
}

// ── Email images ────────────────────────────────────────────────────────

fn extension_of(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        _ => "webp",
    }
}

/// An image for an email: we put it on disk and answer with the address at which
/// anyone will see it: the email shows it without signing in.
pub async fn add_media(
    State(state): State<AppState>,
    jar: CookieJar,
    mut multipart: axum::extract::Multipart,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let fail = |text: String| axum::Json(serde_json::json!({ "ok": false, "error": text })).into_response();

    let mut picture: Option<(String, Vec<u8>)> = None;
    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() == Some("file") {
            let name = field.file_name().unwrap_or("image").to_string();
            match field.bytes().await {
                Ok(bytes) => picture = Some((name, bytes.to_vec())),
                Err(_) => return fail(crate::i18n::word("picture_failed")),
            }
        }
    }
    let Some((name, bytes)) = picture else { return fail(crate::i18n::word("picture_failed")) };
    let Some(mime) = super::compose::picture_kind(&bytes) else { return fail(crate::i18n::word("picture_not_image")) };
    if bytes.len() > MEDIA_MAX {
        return fail(crate::i18n::word("mailing_media_heavy"));
    }
    if state.store.media_weight(user.id).unwrap_or(0) + bytes.len() as i64 > MEDIA_ROOM {
        return fail(crate::i18n::word("mailing_media_full"));
    }

    let saved = (|| -> anyhow::Result<String> {
        let token = crate::store::outreach::new_token()?;
        let dir = state.data_dir.join("media");
        std::fs::create_dir_all(&dir)?;
        let file = format!("{token}.{}", extension_of(mime));
        let path = dir.join(&file);
        std::fs::write(&path, &bytes)?;
        state.store.add_media(user.id, &token, &name, mime, bytes.len() as i64, &path.to_string_lossy())?;
        Ok(file)
    })();

    match saved {
        Ok(file) => axum::Json(serde_json::json!({ "ok": true, "url": format!("{}/m/{file}", crate::outreach::public_base()) })).into_response(),
        Err(e) => {
            tracing::warn!("email image not saved: {e:#}");
            fail(crate::i18n::word("picture_failed"))
        }
    }
}

/// A token is sixteen bytes in hex. Nothing else from
/// the address reaches the database.
fn token_ok(token: &str) -> bool {
    token.len() == 32 && token.chars().all(|c| c.is_ascii_hexdigit())
}

/// Serves an email image. Without signing in: the subscriber's mail program
/// shows it.
pub async fn media(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    let token = name.split('.').next().unwrap_or("");
    if !token_ok(token) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(Some(found)) = state.store.media_by_token(token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(bytes) = tokio::fs::read(&found.path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, found.mime),
            // An image's address never changes: a new image means a new address.
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable".to_string()),
        ],
        bytes,
    )
        .into_response()
}

// ── Email counters ──────────────────────────────────────────────────────

/// A transparent 1×1 dot.
const PIXEL: [u8; 43] = [
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0x21, 0xf9, 0x04,
    0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b,
];

/// The email was opened: the mail program requested the counter image. The dot
/// is always served, for someone else's token too: from the answer one cannot learn
/// whether the email exists.
pub async fn open_pixel(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    let token = name.strip_suffix(".gif").unwrap_or(&name);
    if token_ok(token) {
        // A token of a mailing email or of a campaign email: they share
        // a counter, but the records differ.
        let noted = match state.store.note_open(token) {
            Ok(true) => Ok(true),
            Ok(false) => crate::outreach::opened(&state.store, token),
            Err(e) => Err(e),
        };
        if let Err(e) = noted {
            tracing::warn!("email open not recorded: {e:#}");
        }
    }
    (
        [
            (header::CONTENT_TYPE, "image/gif"),
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate, private"),
        ],
        PIXEL,
    )
        .into_response()
}

/// An address for a redirect header: everything that is not ASCII, as codes.
fn ascii_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len() + 16);
    for byte in url.bytes() {
        if byte.is_ascii_graphic() { out.push(byte as char) } else { out.push_str(&format!("%{byte:02X}")) }
    }
    out
}

/// A click on an email link. Where to lead is said by the link id, not by the address
/// in the request: the counter must not be able to send a person anywhere in
/// our name.
pub async fn click(State(state): State<AppState>, Path((token, n)): Path<(String, i64)>) -> Response {
    if !token_ok(&token) || n < 0 {
        return StatusCode::NOT_FOUND.into_response();
    }
    let found = match mailing::click(&state.store, &token, n) {
        Ok(None) => crate::outreach::clicked(&state.store, &token, n),
        other => other,
    };
    let target = match found {
        Ok(Some(url)) => url,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::warn!("email link click not recorded: {e:#}");
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    match HeaderValue::from_str(&ascii_url(&target)) {
        Ok(location) => (StatusCode::FOUND, [(header::LOCATION, location)]).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

// ── Subscribing: what the subscriber sees ───────────────────────────────

/// The list's language, from those the client knows.
fn locale_of(list: &List) -> &'static str {
    crate::i18n::available().into_iter().map(|(code, _)| code).find(|code| *code == list.lang).unwrap_or(crate::i18n::FALLBACK)
}

/// The subscribe page in one of its states: `form`, `check`, `in`,
/// `confirm`, `closed`, `unknown`.
fn join_view(state: &AppState, jar: &CookieJar, list: Option<&List>, stage: &str, token: &str, trouble: &str) -> Response {
    let locale = list.map(locale_of).unwrap_or(crate::i18n::FALLBACK);
    let ctx = page_context(locale, jar);

    let rendered = state.templates.get_template("subscribe.html").and_then(|template| {
        template.render(minijinja::context! {
            t => ctx.dict.clone(),
            locale => ctx.locale,
            asset_version => asset_version(),
            look => ctx.look,
            stage => stage,
            list_name => list.map(|l| l.name.clone()).unwrap_or_default(),
            key => list.map(|l| l.key.clone()).unwrap_or_default(),
            confirm => list.is_some_and(|l| l.confirm),
            token => token,
            trouble => trouble,
        })
    });

    match rendered {
        Ok(html) => {
            let status = match stage {
                "unknown" => StatusCode::NOT_FOUND,
                _ if !trouble.is_empty() => StatusCode::BAD_REQUEST,
                _ => StatusCode::OK,
            };
            (status, Html(html)).into_response()
        }
        Err(e) => render_error(e.into()),
    }
}

/// The list's subscribe page: the one the "subscribe" link leads to.
pub async fn join_page(State(state): State<AppState>, jar: CookieJar, Path(key): Path<String>) -> Response {
    match state.store.list_by_key(&key) {
        Ok(Some(list)) if list.open => join_view(&state, &jar, Some(&list), "form", "", ""),
        Ok(Some(list)) => join_view(&state, &jar, Some(&list), "closed", "", ""),
        _ => join_view(&state, &jar, None, "unknown", "", ""),
    }
}

/// How many times the subscribe form may be sent from one address to one
/// list in ten minutes. The form is open to everyone, and without a limit it could be used
/// to flood other people's mailboxes with confirmation emails.
const JOIN_LIMIT: u32 = 20;
const JOIN_WINDOW: i64 = 600;

/// How many addresses a list accepts from the form per hour: a limit for the case
/// when the form is sent from a thousand addresses at once.
const JOIN_HOURLY: i64 = 600;

/// Whether one more form from this visitor can be accepted. `who` is the visitor's
/// address and the list, `now` is the current time.
fn join_allowed(who: &str, now: i64) -> bool {
    static HITS: OnceLock<Mutex<HashMap<String, (i64, u32)>>> = OnceLock::new();
    let Ok(mut hits) = HITS.get_or_init(Default::default).lock() else {
        return true;
    };
    // We do not pile up memory of old visitors.
    if hits.len() > 10_000 {
        hits.retain(|_, (since, _)| now - *since < JOIN_WINDOW);
    }
    let entry = hits.entry(who.to_string()).or_insert((now, 0));
    if now - entry.0 >= JOIN_WINDOW {
        *entry = (now, 0);
    }
    entry.1 += 1;
    entry.1 <= JOIN_LIMIT
}

/// Subscribe form fields: from an ordinary form or from JSON.
fn join_fields(headers: &HeaderMap, body: &[u8]) -> Vec<(String, String)> {
    let kind = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    if kind.contains("json") {
        return match serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(body) {
            Ok(map) => map
                .into_iter()
                .filter_map(|(key, value)| match value {
                    serde_json::Value::String(text) => Some((key, text)),
                    serde_json::Value::Number(number) => Some((key, number.to_string())),
                    serde_json::Value::Bool(flag) => Some((key, flag.to_string())),
                    _ => None,
                })
                .collect(),
            Err(_) => Vec::new(),
        };
    }
    String::from_utf8_lossy(body)
        .split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let read = |raw: &str| super::percent_decode(&raw.replace('+', " "));
            (!key.is_empty()).then(|| (read(key), read(value)))
        })
        .collect()
}

/// Headers with which the subscribe form can be sent from one's own site
/// by a script: the request carries neither cookies nor secrets, and the answer is open to all.
fn open_to_sites(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("POST, OPTIONS"));
    headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Content-Type, Accept"));
    response
}

/// The browser asks for permission before sending the form with a script.
pub async fn join_preflight() -> Response {
    open_to_sites(StatusCode::NO_CONTENT.into_response())
}

/// Subscribing: a form on our page, a form on someone else's site, or a request
/// from a script there.
pub async fn join(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    let kind = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    let wants_json = kind.contains("json") || (accept.contains("application/json") && !accept.contains("text/html"));

    let list = match state.store.list_by_key(&key) {
        Ok(Some(list)) => list,
        _ => {
            return open_to_sites(if wants_json {
                (StatusCode::NOT_FOUND, axum::Json(serde_json::json!({ "ok": false, "error": "unknown list" }))).into_response()
            } else {
                join_view(&state, &jar, None, "unknown", "", "")
            });
        }
    };
    // A refusal in the list's words: the subscriber reads them, not the owner.
    let refuse = |status: StatusCode, stage: &str, text: String| {
        open_to_sites(if wants_json {
            (status, axum::Json(serde_json::json!({ "ok": false, "error": text }))).into_response()
        } else {
            let mut page = join_view(&state, &jar, Some(&list), stage, "", &text);
            *page.status_mut() = status;
            page
        })
    };

    if !list.open {
        return refuse(StatusCode::FORBIDDEN, "closed", mailing::list_word(&list, "join_closed"));
    }

    // The count goes by the list's token, not by id: the database gives a deleted list's
    // id to the next one, and a new list would inherit someone else's
    // exhausted limit.
    let ip = super::client_ip(&headers);
    if !join_allowed(&format!("{ip}/{}", list.key), chrono::Utc::now().timestamp())
        || state.store.joins_last_hour(list.id).unwrap_or(0) >= JOIN_HOURLY
    {
        return refuse(StatusCode::TOO_MANY_REQUESTS, "form", mailing::list_word(&list, "join_slow"));
    }

    let mut new = NewSubscriber { ip, ..Default::default() };
    let mut trap = false;
    for (key, value) in join_fields(&headers, &body) {
        let value = value.trim().chars().take(200).collect::<String>();
        match key.to_lowercase().as_str() {
            "email" => new.email = value,
            "name" => new.name = value,
            // A field a person does not see: only a robot fills it in.
            "website" => trap = !value.is_empty(),
            "tags" => new.tags = mailing::tags_of(&value).into_iter().take(5).collect(),
            _ if !value.is_empty() && new.fields.len() < 10 && key.chars().count() <= 40 => {
                new.fields.insert(key, serde_json::Value::String(value));
            }
            _ => {}
        }
    }

    let asked = if trap {
        // We answer a robot as a person: let it think it worked.
        if list.confirm { mailing::Asked::Check } else { mailing::Asked::In }
    } else {
        if crate::store::mailing::clean_email(&new.email).is_none() {
            return refuse(StatusCode::BAD_REQUEST, "form", mailing::list_word(&list, "join_bad_address"));
        }
        // A typo in the mail service name: the confirmation would go nowhere.
        if let crate::verify::Verdict::Typo(right) = crate::verify::shape(&new.email) {
            return refuse(StatusCode::BAD_REQUEST, "form", format!("{} {right}", mailing::list_word(&list, "join_typo")));
        }
        match mailing::subscribe(&state.store, &list, &new) {
            Ok(asked) => asked,
            Err(e) => {
                tracing::warn!("subscription not saved: {e:#}");
                return refuse(StatusCode::BAD_REQUEST, "form", mailing::list_word(&list, "join_bad_address"));
            }
        }
    };

    let stage = if asked == mailing::Asked::Check { "check" } else { "in" };
    open_to_sites(if wants_json {
        axum::Json(serde_json::json!({ "ok": true, "status": stage })).into_response()
    } else if !list.after_url.is_empty() {
        Redirect::to(&list.after_url).into_response()
    } else {
        join_view(&state, &jar, Some(&list), stage, "", "")
    })
}

/// The confirmation page. Opening it does not yet confirm: links from
/// emails are opened by mail filters too, and subscribing "on visit" would subscribe
/// people without their knowledge.
pub async fn confirm_page(State(state): State<AppState>, jar: CookieJar, Path(token): Path<String>) -> Response {
    if !token_ok(&token) {
        return join_view(&state, &jar, None, "unknown", "", "");
    }
    let Ok(Some(subscriber)) = state.store.subscriber_by_token(&token) else {
        return join_view(&state, &jar, None, "unknown", "", "");
    };
    let list = state.store.mailing_list(subscriber.list_id).ok().flatten();
    let stage = match subscriber.status.as_str() {
        "pending" => "confirm",
        "active" => "in",
        _ => "unknown",
    };
    join_view(&state, &jar, list.as_ref(), stage, &token, "")
}

pub async fn confirm(State(state): State<AppState>, jar: CookieJar, Path(token): Path<String>) -> Response {
    if !token_ok(&token) {
        return join_view(&state, &jar, None, "unknown", "", "");
    }
    match state.store.confirm_subscriber(&token) {
        Ok(Some((subscriber, fresh))) => {
            let list = state.store.mailing_list(subscriber.list_id).ok().flatten();
            // Confirmed right now: from this minute the list's chain runs.
            if let (true, Some(list)) = (fresh, &list) {
                if let Err(e) = mailing::start_series(&state.store, list, subscriber.id) {
                    tracing::warn!("series for {} not started: {e:#}", subscriber.email);
                }
                crate::hooks::subscriber(&state.store, list, &subscriber, "subscriber.confirmed");
            }
            let stage = if subscriber.status == "active" { "in" } else { "unknown" };
            join_view(&state, &jar, list.as_ref(), stage, &token, "")
        }
        Ok(None) => join_view(&state, &jar, None, "unknown", "", ""),
        Err(e) => {
            tracing::error!("subscription confirmation not saved: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Unsubscribing from a list, by the link from an issue email. Called from the unsubscribe
/// page (`outreach::leave*`) when the token turned out to be a mailing
/// email's token. `act` says what to do: `None` shows, `leave` unsubscribes,
/// `back` restores the subscription. `None` in the answer means the email is not ours.
pub fn leave(state: &AppState, jar: &CookieJar, token: &str, act: Option<&str>) -> Option<Response> {
    let delivery = state.store.delivery_by_token(token).ok().flatten()?;
    let mut subscriber = state.store.subscriber(delivery.subscriber_id).ok().flatten()?;
    let list = state.store.mailing_list(subscriber.list_id).ok().flatten()?;

    let mut returned = false;
    match act {
        Some("leave") => {
            let was = subscriber.status.clone();
            if let Ok(Some(now)) = state.store.leave_by_delivery(token) {
                subscriber = now;
                // A second click on the same link is not news.
                if was != subscriber.status {
                    crate::hooks::subscriber(&state.store, &list, &subscriber, "subscriber.unsubscribed");
                }
            }
        }
        Some("back") => {
            returned = state.store.rejoin_by_delivery(token).unwrap_or(false);
            if returned {
                subscriber.status = "active".into();
                crate::hooks::subscriber(&state.store, &list, &subscriber, "subscriber.confirmed");
            }
        }
        _ => {}
    }

    let stage = match (subscriber.status.as_str(), returned) {
        (_, true) => "back",
        ("active" | "pending", _) => "ask",
        _ => "left",
    };
    let ctx = page_context(locale_of(&list), jar);
    let rendered = state.templates.get_template("optout.html").and_then(|template| {
        template.render(minijinja::context! {
            t => ctx.dict.clone(),
            locale => ctx.locale,
            asset_version => asset_version(),
            look => ctx.look,
            stage => stage,
            address => subscriber.email,
            token => token,
            list_name => list.name,
            // Only someone who left on their own can come back with the same link.
            rejoin => subscriber.status == "unsubscribed",
        })
    });
    Some(match rendered {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e.into()),
    })
}

/// The list's last thirty days as a drawing: a line and the area under it in a
/// 600 by 120 box, and the point for today. The bottom of the box is not zero but
/// a little under the lowest day: a list of a thousand that grew by forty should
/// show the growth, not a flat line at the top. A list that never changed
/// draws nothing: a flat line says less than the number beside it.
fn growth_line(points: &[i64]) -> minijinja::Value {
    let (Some(&low), Some(&high)) = (points.iter().min(), points.iter().max()) else {
        return minijinja::Value::from(());
    };
    if low == high || points.len() < 2 {
        return minijinja::Value::from(());
    }
    let floor = (low - (high - low) / 4).max(0);
    let (w, h, pad) = (600.0, 120.0, 8.0);
    let step = w / (points.len() - 1) as f64;
    let y = |v: i64| pad + (h - 2.0 * pad) * (1.0 - (v - floor) as f64 / (high - floor) as f64);
    let line: Vec<String> = points.iter().enumerate().map(|(i, &v)| format!("{:.1},{:.1}", i as f64 * step, y(v))).collect();
    let last = *points.last().unwrap_or(&0);
    minijinja::context! {
        line => format!("M{}", line.join(" L")),
        area => format!("M0,{h} L{} L{w},{h} Z", line.join(" L")),
        x => w,
        y => format!("{:.1}", y(last)),
        delta => last - points[0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_growth_line_shows_change_and_draws_nothing_flat() {
        assert!(growth_line(&[5, 5, 5]).is_none(), "a list that never changed draws nothing");
        assert!(growth_line(&[]).is_none());
        let up = growth_line(&[1000, 1010, 1040]);
        assert_eq!(up.get_attr("delta").unwrap(), minijinja::Value::from(40));
        // The highest day touches the top margin, the lowest stands above the bottom.
        assert_eq!(up.get_attr("y").unwrap().to_string(), "8.0");
        assert!(up.get_attr("line").unwrap().to_string().starts_with("M0.0,"));
    }

    #[test]
    fn a_list_settings_address_is_either_empty_or_real() {
        assert_eq!(web_address("  "), Some(String::new()));
        assert_eq!(web_address(" https://fornax.test/thanks "), Some("https://fornax.test/thanks".into()));
        assert_eq!(web_address("javascript:alert(1)"), None);
        assert_eq!(web_address("//evil.test"), None);
        assert_eq!(web_address("https://a.test/ b"), None);
    }

    #[test]
    fn subscribe_form_fields_are_read_from_a_form_and_from_json() {
        let mut form = HeaderMap::new();
        form.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-www-form-urlencoded"));
        assert_eq!(
            join_fields(&form, "email=olga%40partner.test&name=Zo%C3%AB+V.&website=".as_bytes()),
            vec![("email".to_string(), "olga@partner.test".to_string()), ("name".to_string(), "Zoë V.".to_string()), ("website".to_string(), String::new())]
        );
        let mut json = HeaderMap::new();
        json.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
        let read = join_fields(&json, r#"{"email":"ivan@site.test","age":30,"nested":{"x":1}}"#.as_bytes());
        assert!(read.contains(&("email".to_string(), "ivan@site.test".to_string())));
        assert!(read.contains(&("age".to_string(), "30".to_string())));
        assert_eq!(read.len(), 2, "nested ones do not go into the fields");
        assert!(join_fields(&json, b"not json").is_empty());
    }

    #[test]
    fn the_subscribe_form_cannot_be_sent_endlessly() {
        let now = 1_800_000_000;
        // Twenty times is allowed, the twenty-first is not.
        assert!((0..JOIN_LIMIT).all(|_| join_allowed("203.0.113.9/7", now)));
        assert!(!join_allowed("203.0.113.9/7", now + 5));
        // Another visitor and another list have their own count.
        assert!(join_allowed("203.0.113.10/7", now));
        assert!(join_allowed("203.0.113.9/8", now));
        // The window passed: the count starts over.
        assert!(join_allowed("203.0.113.9/7", now + JOIN_WINDOW));
    }

    #[test]
    fn percent_decoding_does_not_fail_on_a_broken_character() {
        assert_eq!(super::super::percent_decode("%C3%BCber"), "über");
        // A percent sign followed by a character broken in half is just text.
        assert_eq!(super::super::percent_decode("%aü"), "%aü");
        assert_eq!(super::super::percent_decode("100%"), "100%");
        assert_eq!(super::super::percent_decode("%4"), "%4");
        assert_eq!(super::super::percent_decode("a%41"), "aA");
    }

    #[test]
    fn blocks_from_the_form_are_cut_to_what_is_allowed() {
        let many: Vec<Block> = (0..100).map(|n| Block::Text { text: format!("paragraph {n}") }).collect();
        let cleaned = clean_blocks(&serde_json::to_string(&many).unwrap());
        assert_eq!(cleaned.len(), mailing::MAX_BLOCKS);
        let long = serde_json::to_string(&vec![Block::Heading { text: "ü".repeat(BLOCK_TEXT_MAX + 50) }]).unwrap();
        match &clean_blocks(&long)[0] {
            Block::Heading { text } => assert_eq!(text.chars().count(), BLOCK_TEXT_MAX),
            other => panic!("a heading was expected: {other:?}"),
        }
        assert!(clean_blocks("garbage").is_empty());
    }

    #[test]
    fn what_is_typed_in_the_form_becomes_an_issue_edit() {
        let form = IssueForm {
            subject: " Subject ".into(),
            mode: "html".into(),
            html: "<p>Hello</p>".into(),
            tags: "Wholesale, #client".into(),
            active_days: 90,
            quiet_days: -5,
            track_opens: Some("1".into()),
            ..Default::default()
        };
        let edit = edit_of(&form);
        assert_eq!(edit.mode, "html");
        assert_eq!(edit.per_hour, 300, "zero speed means the default one");
        assert!(edit.track_opens && !edit.track_clicks);
        assert_eq!(Segment::parse(&edit.segment), Segment { tags: vec!["wholesale".into(), "client".into()], active_days: 90, quiet_days: 0 });
        assert_eq!(edit.blocks, "[]");
    }

    #[test]
    fn an_issue_stop_reason_reads_as_words() {
        let mut dict = HashMap::new();
        dict.insert("mailing_halted_bounces".to_string(), "Bounces {bad} of {sent}".to_string());
        dict.insert("mailing_halted_server".to_string(), "The server refuses:".to_string());
        dict.insert("mailing_halted_no_box".to_string(), "No mailbox".to_string());
        assert_eq!(halt_text("bounces:5:60", &dict), "Bounces 5 of 60");
        assert_eq!(halt_text("server:550 5.7.1 Relay access denied: no", &dict), "The server refuses: 550 5.7.1 Relay access denied: no");
        assert_eq!(halt_text("no_box", &dict), "No mailbox");
        assert_eq!(halt_text("", &dict), "");
        // A chain has the same reasons and its own words; what it never has, it will not say.
        dict.insert("mailing_series_halted_bounces".to_string(), "Chain: bounces {bad} of {sent}".to_string());
        dict.insert("mailing_series_halted_server".to_string(), "Chain: the server refuses:".to_string());
        assert_eq!(series_halt_text("bounces:10:81", &dict), "Chain: bounces 10 of 81");
        assert_eq!(series_halt_text("server:554 5.7.1 Blocked", &dict), "Chain: the server refuses: 554 5.7.1 Blocked");
        assert_eq!((series_halt_text("", &dict), series_halt_text("no_box", &dict)), (String::new(), String::new()));
        assert_eq!(series_halt_text("down:connection refused", &dict), "", "where there is no word, we keep quiet, without a fragment");
        assert_eq!(halt_text("zzz:1:2", &dict), "");
        assert_eq!((rate(1, 3), rate(2, 3), rate(5, 0)), (33, 67, 0));
    }

    #[test]
    fn a_redirect_address_fits_a_header() {
        assert_eq!(ascii_url("https://fornax.test/über?a=1 2"), "https://fornax.test/%C3%BCber?a=1%202");
        assert!(HeaderValue::from_str(&ascii_url("https://x.test/\r\nSet-Cookie: a=b")).is_ok());
        assert!(!ascii_url("https://x.test/\r\nSet-Cookie: a=b").contains('\n'));
    }
}
